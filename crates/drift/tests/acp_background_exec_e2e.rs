//! Binary-level checks of background exec: a real `drift acp`, a mock LLM that asks for a
//! background command, and a client reading the frames. They check what a user depends on, and
//! the wiring a unit test cannot see: that the command really runs detached from the turn, that its
//! result comes back as a message the model then answers, that `/task` lists and cancels it, and
//! that it is killed when its session closes or the process ends.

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

/// Asks for `args` as a background `tool` call for each new user prompt, and answers `answer` once
/// that call's result (or a background report) is the latest thing in the conversation. Judged on
/// the *last* message, not the whole history, so a second prompt in the same session asks again.
struct Script {
    tool: String,
    args: Value,
    answer: String,
}

impl Respond for Script {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let last =
            body["messages"].as_array().and_then(|m| m.last()).cloned().unwrap_or(Value::Null);
        let last_text = last["content"].to_string();
        let answers = last["role"] == "tool" || last_text.contains("[background task");
        let reply = if answers {
            completion(Some(&self.answer), None, "stop")
        } else {
            completion(
                None,
                Some(json!([{"id":"call_bg","type":"function",
                    "function":{"name":self.tool,"arguments":self.args.to_string()}}])),
                "tool_calls",
            )
        };
        ResponseTemplate::new(200).set_body_json(reply)
    }
}

async fn llm(tool: &str, args: Value, answer: &str) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(Script { tool: tool.into(), args, answer: answer.into() })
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
        .expect("timed out waiting for a frame")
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

    fn tool_results(&self, tool: &str) -> Vec<Value> {
        self.seen
            .iter()
            .filter(|v| v["method"] == "session/update")
            .map(|v| &v["params"]["update"])
            .filter(|u| u["sessionUpdate"] == "tool_call_update" && u["_meta"]["toolName"] == tool)
            .map(|u| match &u["rawOutput"] {
                Value::String(s) => serde_json::from_str(s).unwrap_or(Value::String(s.clone())),
                other => other.clone(),
            })
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_background_command_does_not_hold_the_turn_and_its_result_comes_back_and_is_answered() {
    let home = TempDir::new().unwrap();
    let mock = llm(
        "shell_exec",
        json!({"command": "sleep 1; echo build-output-here; exit 4", "background": true}),
        "I saw it",
    )
    .await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;

    let began = std::time::Instant::now();
    c.prompt(&session, "build it").await;
    assert!(
        began.elapsed() < Duration::from_millis(900),
        "the turn waited for the command: {:?}",
        began.elapsed()
    );
    let started = c.tool_results("shell_exec");
    assert_eq!(started.len(), 1, "{started:#?}");
    assert_eq!(started[0]["status"], "started", "{}", started[0]);
    assert_eq!(started[0]["task_id"], "task-1");

    // the command finishes later; its result is added to the conversation and the model answers it
    let report = c.wait_for_chunk_containing("exited with code 4", 20).await;
    assert!(report.contains("shell_exec [task-1]"), "{report}");
    assert!(report.contains("build-output-here"), "the output is in the report: {report}");
    // the model was shown the report as the newest message of a request, and answered it: the
    // report reaches the client first, the follow-up turn right after, so wait for that request.
    let mut requests = mock.received_requests().await.unwrap();
    for _ in 0..100 {
        if requests.len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        requests = mock.received_requests().await.unwrap();
    }
    let shown = requests.iter().any(|r| {
        let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        body["messages"].as_array().and_then(|m| m.last()).is_some_and(|m| {
            m["role"] == "user" && m["content"].to_string().contains("[background task task-1]")
        })
    });
    assert!(shown, "no request ended with the background report");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn task_lists_a_running_background_command_and_cancel_kills_it() {
    let home = TempDir::new().unwrap();
    let marker = home.path().join("finished");
    let mock = llm(
        "shell_exec",
        json!({"command": format!("sleep 4; touch {}", marker.display()), "background": true}),
        "ok",
    )
    .await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;
    c.prompt(&session, "run it").await;

    c.prompt(&session, "/task").await;
    let listing = c.wait_for_chunk_containing("task-1", 10).await;
    assert!(listing.contains("shell_exec"), "{listing}");
    assert!(listing.to_lowercase().contains("running"), "{listing}");

    c.prompt(&session, "/task cancel task-1").await;
    tokio::time::sleep(Duration::from_millis(4600)).await;
    assert!(!marker.exists(), "the command finished its work after /task cancel");
    c.prompt(&session, "/task").await;
    let tasks_after: Vec<String> =
        c.chunks().into_iter().filter(|t| t.contains("task-1")).collect();
    assert!(
        !tasks_after.last().unwrap().to_lowercase().contains("running"),
        "a cancelled task is no longer listed as running: {tasks_after:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_the_session_kills_a_running_background_command() {
    let home = TempDir::new().unwrap();
    let marker = home.path().join("survived_close");
    let mock = llm(
        "shell_exec",
        json!({"command": format!("sleep 3; touch {}", marker.display()), "background": true}),
        "ok",
    )
    .await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;
    c.prompt(&session, "run it").await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    let id = c.send("session/close", json!({"sessionId": session})).await;
    c.until(20, |v| (v["id"] == json!(id)).then_some(())).await;
    tokio::time::sleep(Duration::from_millis(3600)).await;
    assert!(!marker.exists(), "the command outlived the session that started it");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_process_ending_kills_a_running_background_command() {
    for how in ["client closes the channel", "SIGTERM", "SIGINT"] {
        let home = TempDir::new().unwrap();
        let marker = home.path().join("survived_exit");
        let mock = llm(
            "shell_exec",
            json!({"command": format!("sleep 3; touch {}", marker.display()), "background": true}),
            "ok",
        )
        .await;
        write_config(home.path(), &mock.uri(), "");
        let mut c = spawn(home.path());
        let session = c.start(home.path()).await;
        c.prompt(&session, "run it").await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        match how {
            "client closes the channel" => drop(c.stdin.take()),
            "SIGTERM" => signal(&c, "TERM"),
            _ => signal(&c, "INT"),
        }
        let status = timeout(Duration::from_secs(10), c.child.wait()).await;
        assert!(status.is_ok(), "{how}: drift did not exit");
        tokio::time::sleep(Duration::from_millis(3600)).await;
        assert!(!marker.exists(), "{how}: the command outlived drift");
    }
}

#[cfg(unix)]
fn signal(c: &Client, name: &str) {
    let pid = c.child.id().expect("running");
    let status = std::process::Command::new("kill")
        .args([format!("-{name}"), pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_configured_limit_applies_and_a_refusal_says_how_to_free_a_slot() {
    let home = TempDir::new().unwrap();
    let mock = llm("shell_exec", json!({"command": "sleep 5", "background": true}), "ok").await;
    write_config(home.path(), &mock.uri(), "max_background_tasks: 1\n");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;
    c.prompt(&session, "first").await;
    c.prompt(&session, "second").await;
    let results = c.tool_results("shell_exec");
    assert_eq!(results.len(), 2, "{results:#?}");
    assert_eq!(results[0]["status"], "started");
    let refused = results[1]["error"].as_str().unwrap_or_default();
    assert!(refused.contains("limit is 1") && refused.contains("/task cancel"), "{}", results[1]);
    c.prompt(&session, "/task cancel task-1").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_background_runs_turned_off_the_call_is_refused_and_says_what_to_do() {
    let home = TempDir::new().unwrap();
    let mock = llm("shell_exec", json!({"command": "echo hi", "background": true}), "ok").await;
    write_config(home.path(), &mock.uri(), "max_background_tasks: 0\n");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;
    c.prompt(&session, "go").await;
    let results = c.tool_results("shell_exec");
    let refused = results[0]["error"].as_str().unwrap_or_default();
    assert!(refused.contains("max_background_tasks"), "{}", results[0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_without_background_still_blocks_and_returns_its_output_as_before() {
    let home = TempDir::new().unwrap();
    let mock = llm("shell_exec", json!({"command": "echo foreground-result"}), "done").await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path());
    let session = c.start(home.path()).await;
    c.prompt(&session, "go").await;
    let results = c.tool_results("shell_exec");
    assert_eq!(results.len(), 1);
    assert!(
        results[0]["stdout"].as_str().unwrap_or_default().contains("foreground-result"),
        "{}",
        results[0]
    );
    assert!(results[0].get("task_id").is_none(), "{}", results[0]);
}
