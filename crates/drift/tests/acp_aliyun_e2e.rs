//! Binary-level checks of an `aliyun` provider: a real `drift acp` process, a mock DashScope, and a
//! client reading the frames. They check what a user depends on: the configured region/URL reaches
//! the right host and path, the key is sent as a Bearer token, `extra_body` rides on every request,
//! and a rate-limited main model is answered by the fallback model.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn completion(model: &str, text: &str) -> Value {
    json!({"id":"c","object":"chat.completion","created":0,"model":model,
        "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":text,"tool_calls":null}}],
        "usage":{"prompt_tokens":11,"completion_tokens":2,"total_tokens":13}})
}

fn write_config(home: &std::path::Path, provider_yaml: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "default_provider: q\nproviders:\n  q:\n{provider_yaml}\npermissions:\n  mode: bypass\n"
        ),
    )
    .unwrap();
}

struct Client {
    _child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
    seen: Vec<Value>,
}

fn spawn(home: &std::path::Path) -> Client {
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--no-session-persistence"])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("DASHSCOPE_API_KEY")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift");
    let stdin = child.stdin.take().unwrap();
    let out = BufReader::new(child.stdout.take().unwrap());
    Client { _child: child, stdin, out, seen: Vec::new() }
}

impl Client {
    async fn send(&mut self, id: i64, method: &str, params: Value) {
        let mut line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn until<R>(&mut self, mut pred: impl FnMut(&Value) -> Option<R>) -> R {
        timeout(Duration::from_secs(60), async {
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

    /// Runs one prompt; returns the agent's reply text.
    async fn ask(&mut self, home: &std::path::Path) -> String {
        self.send(1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}})).await;
        self.until(|v| (v["id"] == json!(1)).then_some(())).await;
        self.send(2, "session/new", json!({"cwd":home,"mcpServers":[]})).await;
        let sid = self
            .until(|v| {
                (v["id"] == json!(2))
                    .then(|| v["result"]["sessionId"].as_str().map(String::from))?
            })
            .await;
        self.send(
            3,
            "session/prompt",
            json!({"sessionId":sid,"prompt":[{"type":"text","text":"hi"}]}),
        )
        .await;
        self.until(|v| (v["id"] == json!(3)).then_some(())).await;
        self.seen
            .iter()
            .filter(|v| v["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
            .filter_map(|v| v["params"]["update"]["content"]["text"].as_str())
            .collect()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_aliyun_provider_with_a_url_posts_to_compatible_mode_with_its_key_and_extra_body() {
    let home = TempDir::new().unwrap();
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/compatible-mode/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion("qwen-plus", "ni hao")))
        .mount(&mock)
        .await;
    write_config(
        home.path(),
        &format!(
            "    type: aliyun\n    model: qwen-plus\n    api_key: sk-e2e-key\n    base_url: {}/compatible-mode/v1\n    extra_body:\n      enable_thinking: false\n",
            mock.uri()
        ),
    );
    let mut c = spawn(home.path());
    assert_eq!(c.ask(home.path()).await, "ni hao");

    let reqs = mock.received_requests().await.unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].headers.get("authorization").unwrap(), "Bearer sk-e2e-key");
    let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
    assert_eq!(body["model"], "qwen-plus");
    assert_eq!(body["enable_thinking"], false);
    assert!(
        body["tools"].as_array().is_some_and(|t| !t.is_empty()),
        "drift's tools are still sent"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limited_main_model_is_answered_by_the_fallback_and_the_client_sees_that_answer() {
    let home = TempDir::new().unwrap();
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/compatible-mode/v1/chat/completions"))
        .and(body_partial_json(json!({"model": "qwen3.7-plus"})))
        .respond_with(ResponseTemplate::new(429).set_body_json(
            json!({"error":{"message":"Too many requests","code":"limit_requests"}}),
        ))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/compatible-mode/v1/chat/completions"))
        .and(body_partial_json(json!({"model": "qwen3.8-flash"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(completion("qwen3.8-flash", "from the flash model")),
        )
        .mount(&mock)
        .await;
    write_config(
        home.path(),
        &format!(
            "    type: qwen\n    model: qwen3.7-plus\n    api_key: k\n    base_url: {}/compatible-mode/v1\n    fallback_model: qwen3.8-flash\n",
            mock.uri()
        ),
    );
    let mut c = spawn(home.path());
    assert_eq!(c.ask(home.path()).await, "from the flash model");
    let asked: Vec<String> = mock
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| {
            serde_json::from_slice::<Value>(&r.body).unwrap()["model"].as_str().unwrap().into()
        })
        .collect();
    assert_eq!(asked.first().map(String::as_str), Some("qwen3.7-plus"));
    assert_eq!(asked.last().map(String::as_str), Some("qwen3.8-flash"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_region_stops_the_server_with_a_message_naming_the_supported_ones() {
    let home = TempDir::new().unwrap();
    write_config(
        home.path(),
        "    type: aliyun\n    model: qwen-plus\n    api_key: k\n    region: mars-1\n",
    );
    let out = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(["--log-level", "error", "acp", "--no-session-persistence"])
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(!out.status.success(), "a bad region must not start a server");
    let text =
        format!("{}{}", String::from_utf8_lossy(&out.stderr), String::from_utf8_lossy(&out.stdout));
    assert!(text.contains("mars-1") && text.contains("ap-southeast-1"), "{text}");
    assert!(!text.contains("sk-"), "no key in the message: {text}");
}
