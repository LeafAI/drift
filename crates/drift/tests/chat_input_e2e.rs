//! Binary-level checks of `/input` in terminal chat mode: a real `drift chat` with piped stdin and
//! stdout, and a mock LLM. They check what a user depends on: that a line printed by the source
//! interrupts a running turn and becomes the next one, that text is shown as it arrives, that the
//! keyboard still works once a source is running, and that the source dies with the session.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, Command};
use tokio::time::timeout;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

fn completion(content: Option<&str>, tool_calls: Option<Value>, finish: &str) -> Value {
    json!({"id":"c","object":"chat.completion","created":0,"model":"m",
        "choices":[{"index":0,"finish_reason":finish,"message":{"role":"assistant",
        "content":content,"tool_calls":tool_calls}}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
}

/// Answers instantly, except that a request whose newest message mentions "slow" takes 8 seconds,
/// so a test can have a turn in flight when an input source prints a line.
struct Answers;

impl Respond for Answers {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let last = body["messages"]
            .as_array()
            .and_then(|m| m.last())
            .map(|m| m["content"].to_string())
            .unwrap_or_default();
        let text = if last.contains("URGENT") { "handled urgent" } else { "plain answer" };
        let template =
            ResponseTemplate::new(200).set_body_json(completion(Some(text), None, "stop"));
        if last.contains("slow") { template.set_delay(Duration::from_secs(8)) } else { template }
    }
}

async fn llm() -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(Answers)
        .mount(&mock)
        .await;
    mock
}

fn write_config(home: &std::path::Path, base_url: &str, extra: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "{extra}default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    \
             model: m\n    api_key: k\n    base_url: {base_url}\npermissions:\n  mode: bypass\n"
        ),
    )
    .unwrap();
}

struct Chat {
    child: Child,
    stdin: Option<ChildStdin>,
    out: std::sync::Arc<std::sync::Mutex<String>>,
}

fn spawn(home: &std::path::Path) -> Chat {
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "chat", "--no-session-persistence"])
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift chat");
    let stdin = child.stdin.take();
    let out = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    for pipe in [
        Box::new(child.stdout.take().unwrap()) as Box<dyn tokio::io::AsyncRead + Unpin + Send>,
        Box::new(child.stderr.take().unwrap()),
    ] {
        let out = out.clone();
        tokio::spawn(async move {
            let mut pipe = pipe;
            let mut buf = [0u8; 4096];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                out.lock().unwrap().push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
    }
    Chat { child, stdin, out }
}

impl Chat {
    async fn say(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin.write_all(format!("{line}\n").as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
    }

    fn output(&self) -> String {
        self.out.lock().unwrap().clone()
    }

    async fn wait_for(&self, needle: &str, secs: u64) {
        for _ in 0..secs * 20 {
            if self.output().contains(needle) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for {needle:?}; output so far:\n{}", self.output());
    }
}

fn alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

async fn wait_until(what: &str, secs: u64, mut ok: impl FnMut() -> bool) {
    for _ in 0..secs * 20 {
        if ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

async fn requests_mentioning(mock: &MockServer, needle: &str) -> usize {
    mock.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| String::from_utf8_lossy(&r.body).contains(needle))
        .count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_that_cannot_start_is_reported_and_chat_goes_on_working() {
    let home = TempDir::new().unwrap();
    let mock = llm().await;
    write_config(home.path(), &mock.uri(), "");
    let mut chat = spawn(home.path());
    chat.say("/input /no/such/program-xyz").await;
    chat.wait_for("Could not start `/no/such/program-xyz`", 20).await;
    chat.say("hello there").await;
    chat.wait_for("plain answer", 20).await;
    chat.say("exit").await;
    assert!(timeout(Duration::from_secs(10), chat.child.wait()).await.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_from_the_source_queues_behind_a_running_turn_and_the_keyboard_still_works() {
    let home = TempDir::new().unwrap();
    let mock = llm().await;
    write_config(home.path(), &mock.uri(), "");
    let pidfile = home.path().join("pid");
    let mut chat = spawn(home.path());

    chat.say(&format!(
        "/input sh -c \"echo $$ > {}; sleep 4; echo URGENT now; sleep 60\"",
        pidfile.display()
    ))
    .await;
    chat.wait_for("Reading input from", 20).await;
    chat.say("slow task").await;
    wait_until("the slow request", 10, || {
        futures_lite_block(requests_mentioning(&mock, "slow task")) > 0
    })
    .await;

    chat.wait_for("plain answer", 20).await;
    chat.wait_for("handled urgent", 20).await;
    assert!(!chat.out.lock().unwrap().contains("(interrupted by input)"));
    assert!(requests_mentioning(&mock, "URGENT now").await >= 1);

    // the keyboard works while the source is still running
    chat.say("and a typed line").await;
    wait_until("the typed request", 20, || {
        futures_lite_block(requests_mentioning(&mock, "and a typed line")) > 0
    })
    .await;

    // the source dies with the session
    let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
    assert!(alive(pid));
    chat.say("exit").await;
    assert!(timeout(Duration::from_secs(10), chat.child.wait()).await.is_ok(), "chat did not exit");
    wait_until("the source to die", 10, || !alive(pid)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_is_shown_as_it_arrives_and_only_a_newline_starts_a_turn_in_chat() {
    let home = TempDir::new().unwrap();
    let mock = llm().await;
    write_config(home.path(), &mock.uri(), "");
    let mut chat = spawn(home.path());
    chat.say("/input sh -c \"printf 'half-wr'; sleep 2; printf 'itten line\\n'; sleep 60\"").await;
    chat.wait_for("half-wr", 20).await;
    assert_eq!(requests_mentioning(&mock, "half-wr").await, 0, "sent before the newline");
    chat.wait_for("itten line", 20).await;
    chat.wait_for("plain answer", 20).await;
    assert_eq!(requests_mentioning(&mock, "half-written line").await, 1);
    chat.say("/input stop").await;
    chat.wait_for("Stopped input source", 20).await;
    chat.say("exit").await;
    assert!(timeout(Duration::from_secs(10), chat.child.wait()).await.is_ok());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_source_prints_is_never_run_as_a_command_in_chat() {
    let home = TempDir::new().unwrap();
    let marker = home.path().join("must-not-exist");
    let mock = llm().await;
    write_config(home.path(), &mock.uri(), "");
    let mut chat = spawn(home.path());
    chat.say(&format!(
        "/input sh -c \"echo '!touch {}'; echo '/cancel'; sleep 60\"",
        marker.display()
    ))
    .await;
    chat.wait_for("plain answer", 20).await;
    assert!(!marker.exists(), "a `!` line from a source ran as a shell escape");
    assert_eq!(
        requests_mentioning(&mock, "/cancel").await,
        1,
        "the line went to the model as text"
    );
    chat.say("exit").await;
    assert!(timeout(Duration::from_secs(10), chat.child.wait()).await.is_ok());
}

fn futures_lite_block<F: std::future::Future>(f: F) -> F::Output {
    tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(f))
}

/// An HTTP-successful refusal must surface an error, and the chat must remain usable.
struct RefusalThenAnswer;

impl Respond for RefusalThenAnswer {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let followup = request
            .body
            .windows(b"FOLLOWUP_CHAT_PROMPT".len())
            .any(|w| w == b"FOLLOWUP_CHAT_PROMPT");
        let stop_reason = if followup { "end_turn" } else { "refusal" };
        let output_tokens = if followup { 3 } else { 0 };
        if body["stream"] == true {
            let start = json!({"type":"message_start","message":{"usage":{"input_tokens":55,"output_tokens":0}}});
            let mut sse = format!("event: message_start\ndata: {start}\n\n");
            if followup {
                let text = json!({"type":"content_block_delta","delta":{"type":"text_delta","text":"FOLLOWUP_CHAT_OK"}});
                sse.push_str(&format!("event: content_block_delta\ndata: {text}\n\n"));
            }
            let end = json!({"type":"message_delta","delta":{"stop_reason":stop_reason},"usage":{"output_tokens":output_tokens}});
            sse.push_str(&format!(
                "event: message_delta\ndata: {end}\n\nevent: message_stop\ndata: {{}}\n\n"
            ));
            ResponseTemplate::new(200).set_body_raw(sse, "text/event-stream")
        } else {
            let content = if followup {
                json!([{"type":"text","text":"FOLLOWUP_CHAT_OK"}])
            } else {
                json!([])
            };
            ResponseTemplate::new(200).set_body_json(json!({
                "id":"msg","model":"m","stop_reason":stop_reason,"content":content,
                "usage":{"input_tokens":55,"output_tokens":output_tokens}
            }))
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refusal_is_visible_in_chat_and_the_next_prompt_still_works() {
    for provider in ["anthropic", "anthropic-compatible"] {
        for stream in [false, true] {
            let home = TempDir::new().unwrap();
            let mock = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/messages"))
                .respond_with(RefusalThenAnswer)
                .expect(2)
                .mount(&mock)
                .await;
            let dir = home.path().join(".drift");
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("config.yaml"), format!(
                "stream: {stream}\ndefault_provider: mock\nproviders:\n  mock:\n    type: {provider}\n    auth_type: bearer\n    model: m\n    api_key: k\n    base_url: {}\npermissions:\n  mode: bypass\n", mock.uri()
            )).unwrap();
            let mut chat = spawn(home.path());
            chat.say("REFUSAL_CHAT_PROMPT").await;
            chat.wait_for("stop_reason=refusal", 20).await;
            chat.wait_for("55 in · 0 out", 20).await;
            chat.say("FOLLOWUP_CHAT_PROMPT").await;
            chat.wait_for("FOLLOWUP_CHAT_OK", 20).await;
            chat.say("exit").await;
            assert!(
                timeout(Duration::from_secs(10), chat.child.wait())
                    .await
                    .unwrap()
                    .unwrap()
                    .success()
            );
            let requests = mock.received_requests().await.unwrap();
            assert_eq!(requests.len(), 2, "refusal must not be retried");
            let second: Value = serde_json::from_slice(&requests[1].body).unwrap();
            assert!(
                second["messages"].as_array().unwrap().iter().all(|m| m["role"] != "assistant"),
                "refusal must not leave an empty assistant message"
            );
        }
    }
}
