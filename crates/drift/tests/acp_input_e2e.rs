//! Binary-level checks of background exec: a real `drift acp`, a mock LLM that asks for a
//! background command, and a client reading the frames. They check what a user depends on, and
//! the wiring a unit test cannot see: that the command really runs detached from the turn, that its
//! result comes back as a message the model then answers, that `/task` lists and cancels it, and
//! that it is killed when its session closes or the process ends.

// All fixtures launch POSIX shell commands; process-tree checks additionally
// use Unix signals and kill(1). Keep this suite on its supported platforms.
#![cfg(unix)]

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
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

struct Client {
    child: Child,
    stdin: Option<ChildStdin>,
    out: BufReader<ChildStdout>,
    seen: Vec<Value>,
    next: i64,
}

fn spawn(home: &std::path::Path) -> Client {
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--no-session-persistence"])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift");
    let stdin = child.stdin.take();
    let out = BufReader::new(child.stdout.take().unwrap());
    Client { child, stdin, out, seen: Vec::new(), next: 0 }
}

impl Client {
    async fn send(&mut self, method: &str, params: Value) -> i64 {
        self.next += 1;
        let mut line =
            json!({"jsonrpc":"2.0","id":self.next,"method":method,"params":params}).to_string();
        line.push('\n');
        let stdin = self.stdin.as_mut().expect("stdin is open");
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
        self.next
    }

    async fn until<R>(&mut self, secs: u64, mut pred: impl FnMut(&Value) -> Option<R>) -> R {
        timeout(Duration::from_secs(secs), async {
            loop {
                let mut line = String::new();
                if self.out.read_line(&mut line).await.unwrap() == 0 {
                    panic!("drift closed stdout; frames: {:#?}", self.seen);
                }
                let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
                self.seen.push(v.clone());
                if let Some(found) = pred(&v) {
                    return found;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for a frame; seen: {:#?}", self.seen))
    }

    async fn start(&mut self, cwd: &std::path::Path) -> String {
        let id =
            self.send("initialize", json!({"protocolVersion":1,"clientCapabilities":{}})).await;
        self.until(30, |v| (v["id"] == json!(id)).then_some(())).await;
        let id = self.send("session/new", json!({"cwd":cwd,"mcpServers":[]})).await;
        self.until(30, |v| {
            (v["id"] == json!(id)).then(|| v["result"]["sessionId"].as_str().map(String::from))?
        })
        .await
    }

    async fn prompt(&mut self, session: &str, text: &str) {
        let id = self
            .send(
                "session/prompt",
                json!({"sessionId":session,"prompt":[{"type":"text","text":text}]}),
            )
            .await;
        self.until(60, |v| (v["id"] == json!(id)).then_some(())).await;
    }

    /// The text of every agent message chunk and thought chunk seen so far.
    fn chunks(&self) -> Vec<String> {
        self.seen
            .iter()
            .filter(|v| v["method"] == "session/update")
            .filter(|v| {
                matches!(
                    v["params"]["update"]["sessionUpdate"].as_str(),
                    Some("agent_message_chunk" | "agent_thought_chunk")
                )
            })
            .filter_map(|v| v["params"]["update"]["content"]["text"].as_str().map(String::from))
            .collect()
    }

    async fn wait_for_chunk_containing(&mut self, needle: &str, secs: u64) -> String {
        if let Some(found) = self.chunks().into_iter().find(|c| c.contains(needle)) {
            return found;
        }
        let needle = needle.to_string();
        self.until(secs, |v| {
            let u = &v["params"]["update"];
            matches!(
                u["sessionUpdate"].as_str(),
                Some("agent_message_chunk" | "agent_thought_chunk")
            )
            .then(|| {
                u["content"]["text"].as_str().filter(|t| t.contains(&needle)).map(String::from)
            })
            .flatten()
        })
        .await
    }
}

fn signal(c: &Client, name: &str) {
    let pid = c.child.id().expect("running");
    let status = std::process::Command::new("kill")
        .args([format!("-{name}"), pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

fn alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn pid_from(file: &std::path::Path) -> i32 {
    std::fs::read_to_string(file).expect("pid file").trim().parse().expect("a pid")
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

impl Client {
    fn user_chunks(&self) -> Vec<String> {
        self.seen
            .iter()
            .filter(|v| v["method"] == "session/update")
            .filter(|v| v["params"]["update"]["sessionUpdate"] == "user_message_chunk")
            .filter_map(|v| v["params"]["update"]["content"]["text"].as_str().map(String::from))
            .collect()
    }

    /// Reads frames until `pred` holds for the chunks seen so far.
    async fn wait_for_user_text(&mut self, needle: &str, secs: u64) {
        let needle = needle.to_string();
        if self.user_chunks().concat().contains(&needle) {
            return;
        }
        self.until(secs, |v| {
            let u = &v["params"]["update"];
            (u["sessionUpdate"] == "user_message_chunk"
                && u["content"]["text"].as_str().is_some_and(|t| t.contains(&needle)))
            .then_some(())
        })
        .await;
    }

    async fn requests_mentioning(mock: &MockServer, needle: &str) -> usize {
        mock.received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| String::from_utf8_lossy(&r.body).contains(needle))
            .count()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_that_cannot_start_is_answered_with_the_reason() {
    let home = TempDir::new().unwrap();
    let mock = llm().await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;

    c.prompt(&session, "/input /no/such/program-xyz --flag").await;
    let reply = c.wait_for_chunk_containing("Could not start", 10).await;
    assert!(reply.contains("/no/such/program-xyz --flag"), "{reply}");
    assert!(reply.to_lowercase().contains("no such file"), "{reply}");

    c.prompt(&session, "/input sh -c \"echo $((6*7)) >&2; exit 9\"").await;
    let reply = c.wait_for_chunk_containing("failed to start", 10).await;
    assert!(reply.contains("exit code 9") && reply.contains("stderr:\n42"), "{reply}");

    c.prompt(&session, "/task").await;
    let tasks = c.chunks().pop().unwrap();
    assert!(!tasks.to_lowercase().contains("running"), "nothing keeps running: {tasks}");
    assert!(mock.received_requests().await.unwrap().is_empty(), "no turn was started");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_line_interrupts_the_running_turn_and_starts_a_new_one() {
    let home = TempDir::new().unwrap();
    let mock = llm().await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;

    // a turn that would take 8 seconds
    let slow = c
        .send(
            "session/prompt",
            json!({"sessionId": session, "prompt": [{"type": "text", "text": "slow task"}]}),
        )
        .await;
    for _ in 0..200 {
        if Client::requests_mentioning(&mock, "slow task").await > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(Client::requests_mentioning(&mock, "slow task").await > 0, "the turn never started");

    let began = std::time::Instant::now();
    c.prompt(&session, "/input sh -c \"sleep 0.5; echo URGENT now; sleep 30\"").await;
    // The `/input` reply and the cancelled turn's answer may arrive in either order.
    let already =
        c.seen.iter().find(|v| v["id"] == json!(slow)).map(|v| v["result"]["stopReason"].clone());
    let stop_reason = match already {
        Some(reason) => reason,
        None => {
            c.until(6, |v| (v["id"] == json!(slow)).then(|| v["result"]["stopReason"].clone()))
                .await
        }
    };
    assert_eq!(stop_reason, "cancelled", "the line must interrupt the turn in flight");
    assert!(began.elapsed() < Duration::from_secs(6), "{:?}", began.elapsed());

    c.wait_for_chunk_containing("handled urgent", 15).await;
    c.wait_for_user_text("URGENT now", 5).await;
    assert!(Client::requests_mentioning(&mock, "URGENT now").await >= 1);

    c.prompt(&session, "/input stop").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn text_is_echoed_as_it_arrives_but_only_a_newline_starts_a_turn() {
    let home = TempDir::new().unwrap();
    let mock = llm().await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;

    c.prompt(
        &session,
        "/input sh -c \"printf 'half-wr'; sleep 2; printf 'itten line\\n'; sleep 30\"",
    )
    .await;
    c.wait_for_user_text("half-wr", 10).await;
    assert_eq!(
        Client::requests_mentioning(&mock, "half-wr").await,
        0,
        "nothing is sent to the model before the newline"
    );
    c.wait_for_user_text("itten line", 10).await;
    c.wait_for_chunk_containing("plain answer", 15).await;
    assert_eq!(Client::requests_mentioning(&mock, "half-written line").await, 1);
    let echoed = c.user_chunks().concat();
    assert!(echoed.contains("half-written line"), "{echoed:?}");

    c.prompt(&session, "/input stop").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn input_lists_the_same_command_once_and_stop_kills_its_whole_process_tree() {
    let home = TempDir::new().unwrap();
    let mock = llm().await;
    write_config(home.path(), &mock.uri(), "");
    let pidfile = home.path().join("pid");
    let childfile = home.path().join("child");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;

    let cmd = format!(
        "/input sh -c \"echo $$ > {}; (sleep 60 & echo $! > {}); sleep 60\"",
        pidfile.display(),
        childfile.display()
    );
    c.prompt(&session, &cmd).await;
    c.wait_for_chunk_containing("Reading input from", 10).await;
    wait_until("the pid files", 10, || pidfile.exists() && childfile.exists()).await;
    let (parent, grandchild) = (pid_from(&pidfile), pid_from(&childfile));
    assert!(alive(parent) && alive(grandchild));

    c.prompt(&session, &cmd).await;
    c.wait_for_chunk_containing("already running as task-1", 10).await;
    c.prompt(&session, "/input").await;
    let listing = c.wait_for_chunk_containing("Input sources", 10).await;
    assert!(listing.contains("task-1") && listing.contains("Running"), "{listing}");
    c.prompt(&session, "/task").await;
    let tasks = c.wait_for_chunk_containing("[`input`]", 10).await;
    assert!(tasks.contains("task-1"), "{tasks}");

    c.prompt(&session, "/input stop").await;
    c.wait_for_chunk_containing("Stopped input source task-1", 10).await;
    wait_until("both processes to die", 10, || !alive(parent) && !alive(grandchild)).await;
    assert!(mock.received_requests().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_the_session_kills_an_input_source() {
    let home = TempDir::new().unwrap();
    let mock = llm().await;
    write_config(home.path(), &mock.uri(), "");
    let pidfile = home.path().join("pid");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;
    c.prompt(&session, &format!("/input sh -c \"echo $$ > {}; sleep 60\"", pidfile.display()))
        .await;
    wait_until("the pid file", 10, || pidfile.exists()).await;
    let pid = pid_from(&pidfile);
    assert!(alive(pid));

    let id = c.send("session/close", json!({"sessionId": session})).await;
    c.until(20, |v| (v["id"] == json!(id)).then_some(())).await;
    wait_until("the input source to die", 10, || !alive(pid)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_process_ending_kills_an_input_source() {
    for how in ["client closes the channel", "SIGTERM", "SIGINT"] {
        let home = TempDir::new().unwrap();
        let mock = llm().await;
        write_config(home.path(), &mock.uri(), "");
        let pidfile = home.path().join("pid");
        let mut c = spawn(home.path());
        let session = c.start(home.path()).await;
        c.prompt(&session, &format!("/input sh -c \"echo $$ > {}; sleep 60\"", pidfile.display()))
            .await;
        wait_until("the pid file", 10, || pidfile.exists()).await;
        let pid = pid_from(&pidfile);
        match how {
            "client closes the channel" => drop(c.stdin.take()),
            "SIGTERM" => signal(&c, "TERM"),
            _ => signal(&c, "INT"),
        }
        let status = timeout(Duration::from_secs(10), c.child.wait()).await;
        assert!(status.is_ok(), "{how}: drift did not exit");
        wait_until("the input source to die", 10, || !alive(pid)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_that_ends_on_its_own_tells_the_user_and_frees_its_slot() {
    let home = TempDir::new().unwrap();
    let mock = llm().await;
    write_config(home.path(), &mock.uri(), "max_background_tasks: 1\n");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;

    c.prompt(&session, "/input sh -c \"sleep 1.5; echo $((6*7)) >&2; exit 3\"").await;
    let notice = c.wait_for_chunk_containing("ended (exit code 3)", 15).await;
    assert!(notice.contains("stderr:\n42"), "{notice}");
    c.prompt(&session, "/input sh -c \"sleep 30\"").await;
    let reply = c.wait_for_chunk_containing("(task-2)", 10).await;
    assert!(reply.contains("Reading input from"), "the slot of the ended source was free: {reply}");
    c.prompt(&session, "/input stop").await;
}
