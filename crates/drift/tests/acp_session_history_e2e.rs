//! Loading only the end of a session's history and paging back through the rest, against a
//! real `drift acp --listen` over WebSocket.
//!
//! The sessions are written to disk by the tests themselves (the same files drift writes), so
//! a history can hold exactly the shapes a case needs -- tool calls, calls a script made, file
//! changes -- without scripting a model to produce them.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpStream;
use tokio::process::{Child, Command};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const READ_TIMEOUT: Duration = Duration::from_secs(30);
const HISTORY: &str = "_cc.leafai/session/history";
const LIMIT: &str = "cc.leafai/historyLimit";
const SINCE: &str = "cc.leafai/historySince";
const REPLAY_FIRST: &str = "cc.leafai/replayBeforeResponse";

/// A port nothing is listening on. Probed by connecting, never by binding: see
/// `acp_ws_e2e.rs::free_port` for why a bound probe socket leaks into spawned children.
async fn free_port() -> u16 {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    loop {
        let step = NEXT.fetch_add(1, Ordering::Relaxed);
        let offset = (std::process::id() as u16).wrapping_mul(131).wrapping_add(step) % 20_000;
        // Below the ephemeral range (from 32768 on Linux): a port there can be taken by some
        // outgoing connection between this check and the server binding it.
        let port = 10_000 + offset;
        if TcpStream::connect(("127.0.0.1", port)).await.is_err() {
            return port;
        }
    }
}

struct Server {
    home: TempDir,
    addr: String,
    _child: Child,
}

impl Server {
    /// Starts drift with session persistence under a fresh home, talking to `llm_url`.
    async fn start(llm_url: &str) -> Self {
        Self::start_with_hooks(llm_url, None).await
    }

    /// Like [`Self::start`], with this `hooks.yaml`.
    async fn start_with_hooks(llm_url: &str, hooks: Option<&str>) -> Self {
        let home = TempDir::new().unwrap();
        let config_dir = home.path().join(".drift");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("config.yaml"),
            format!(
                "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    \
                 model: gpt-4o-mini\n    api_key: test-key\n    base_url: {llm_url}\n"
            ),
        )
        .unwrap();
        if let Some(hooks) = hooks {
            std::fs::write(config_dir.join("hooks.yaml"), hooks).unwrap();
        }
        let addr = format!("127.0.0.1:{}", free_port().await);
        let child = Command::new(env!("CARGO_BIN_EXE_drift"))
            .args(["--log-level", "warn", "acp", "--loop", "__e2e_none__", "--listen", &addr])
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn drift");
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while reqwest::get(format!("http://{addr}/status")).await.is_err() {
            assert!(std::time::Instant::now() < deadline, "drift never came up at {addr}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Self { home, addr, _child: child }
    }

    /// Starts drift with a model that is never called.
    async fn offline() -> Self {
        Self::start("http://127.0.0.1:9/v1").await
    }

    fn cwd(&self) -> String {
        self.home.path().to_str().unwrap().to_string()
    }

    /// Writes a saved session: the files drift itself keeps for one.
    fn seed(&self, id: &str, messages: &[Value]) -> std::path::PathBuf {
        assert!(messages.len() < 86_400, "one timestamp a second, within one day");
        let dir = self.home.path().join(".drift/sessions/seeded").join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let metadata = json!({
            "id": id, "name": format!("Seeded {id}"), "created_at": "2026-01-01T00:00:00+00:00",
            "model": null, "status": "Active", "project_name": "seeded", "mode": null,
            "config": {}, "cwd": self.cwd(),
        });
        std::fs::write(dir.join("metadata.json"), metadata.to_string()).unwrap();
        let stamped: Vec<Value> = messages
            .iter()
            .enumerate()
            .map(|(i, message)| {
                let mut message = message.clone();
                message["compactable"] = json!(true);
                message["ts"] = json!(format!(
                    "2026-01-01T{:02}:{:02}:{:02}Z",
                    i / 3600,
                    (i / 60) % 60,
                    i % 60
                ));
                message
            })
            .collect();
        std::fs::write(dir.join("messages.json"), Value::Array(stamped).to_string()).unwrap();
        dir
    }
}

fn append_lines(file: &Path, lines: &[Value]) {
    let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
    std::fs::write(file, text).unwrap();
}

fn system() -> Value {
    json!({ "role": "system", "content": "be helpful" })
}
fn user(text: &str) -> Value {
    json!({ "role": "user", "content": text })
}
fn assistant(text: &str) -> Value {
    json!({ "role": "assistant", "content": text })
}
fn call(id: &str, tool: &str) -> Value {
    json!({ "role": "tool_call", "tool_name": tool, "tool_call_id": id, "input": { "arg": id } })
}
fn result(id: &str, tool: &str) -> Value {
    json!({ "role": "tool", "tool_name": tool, "tool_call_id": id, "output": format!("out {id}") })
}

/// `turns` exchanges of one user message and one reply, after the system prompt.
fn conversation(turns: usize) -> Vec<Value> {
    let mut messages = vec![system()];
    for i in 0..turns {
        messages.push(user(&format!("question {i}")));
        messages.push(assistant(&format!("answer {i}")));
    }
    messages
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// One WebSocket connection, already initialized.
struct Client {
    ws: WsStream,
    next_id: i64,
    capabilities: Value,
}

impl Client {
    async fn connect(server: &Server) -> Self {
        let url = format!("ws://{}/acp", server.addr);
        let (ws, _) = timeout(READ_TIMEOUT, tokio_tungstenite::connect_async(&url))
            .await
            .expect("connect timed out")
            .expect("connect failed");
        let mut client = Self { ws, next_id: 1, capabilities: Value::Null };
        let init = json!({ "protocolVersion": 1, "clientCapabilities": {} });
        let response = client.call("initialize", init).await;
        client.capabilities = response["result"]["agentCapabilities"].clone();
        client
    }

    /// Sends a request without waiting for its answer, and returns its id.
    async fn send(&mut self, method: &str, params: Value) -> i64 {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.ws.send(Message::text(frame.to_string())).await.expect("send failed");
        id
    }

    async fn frame(&mut self) -> Value {
        timeout(READ_TIMEOUT, async {
            loop {
                let message = self.ws.next().await.expect("stream ended").expect("stream error");
                if let Message::Text(text) = message
                    && let Ok(value) = serde_json::from_str::<Value>(&text)
                {
                    return value;
                }
            }
        })
        .await
        .expect("timed out waiting for a frame")
    }

    /// Reads until the response to `id`, and returns it with every frame that came first.
    async fn until_response(&mut self, id: i64) -> (Value, Vec<Value>) {
        let mut before = Vec::new();
        loop {
            let frame = self.frame().await;
            if frame.get("id") == Some(&json!(id)) && frame.get("method").is_none() {
                return (frame, before);
            }
            before.push(frame);
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params).await;
        self.until_response(id).await.0
    }

    /// Whatever arrives until the connection has been quiet for a moment.
    async fn drain(&mut self) -> Vec<Value> {
        let mut frames = Vec::new();
        while let Ok(Some(Ok(message))) = timeout(Duration::from_millis(400), self.ws.next()).await
        {
            if let Message::Text(text) = message
                && let Ok(value) = serde_json::from_str::<Value>(&text)
            {
                frames.push(value);
            }
        }
        frames
    }

    /// Loads `session` with the replay sent before the response, so the frames ahead of the
    /// response are exactly the replay. Returns the response and the replayed updates.
    async fn load(&mut self, server: &Server, session: &str, meta: Value) -> (Value, Vec<Value>) {
        let mut meta = meta;
        meta[REPLAY_FIRST] = json!(true);
        let params =
            json!({ "sessionId": session, "cwd": server.cwd(), "mcpServers": [], "_meta": meta });
        let id = self.send("session/load", params).await;
        let (response, before) = self.until_response(id).await;
        (response, history_updates(&before, session))
    }

    async fn page(&mut self, session: &str, before: &Value, limit: usize) -> Value {
        let params = json!({ "sessionId": session, "before": before, "limit": limit });
        self.call(HISTORY, params).await
    }
}

/// The `session/update`s for `session` among `frames` that replay history (not the command
/// list a load also sends).
fn history_updates(frames: &[Value], session: &str) -> Vec<Value> {
    frames
        .iter()
        .filter(|f| f["method"] == "session/update" && f["params"]["sessionId"] == session)
        .map(|f| f["params"]["update"].clone())
        .filter(|update| update["sessionUpdate"] != "available_commands_update")
        .collect()
}

/// A short name for an update, to compare sequences by.
fn label(update: &Value) -> String {
    let text = || update["content"]["text"].as_str().unwrap_or_default().to_string();
    let id = || update["toolCallId"].as_str().unwrap_or_default().to_string();
    match update["sessionUpdate"].as_str().unwrap_or("?") {
        "user_message_chunk" => format!("user:{}", text()),
        "agent_message_chunk" => format!("agent:{}", text()),
        "agent_thought_chunk" => format!("thought:{}", text()),
        "tool_call" => format!("call:{}", id()),
        "tool_call_update" => format!("done:{}", id()),
        other => other.to_string(),
    }
}

fn labels(updates: &[Value]) -> Vec<String> {
    updates.iter().map(label).collect()
}

fn page_updates(page: &Value) -> Vec<Value> {
    page["result"]["updates"].as_array().cloned().unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_server_says_it_can_page_history() {
    let server = Server::offline().await;
    let client = Client::connect(&server).await;
    let capability = &client.capabilities["_meta"]["cc.leafai/sessionHistory"];
    assert_eq!(capability["version"], 1, "{}", client.capabilities);
    assert_eq!(capability["limit"], LIMIT);
    assert_eq!(capability["since"], SINCE);
    assert_eq!(capability["page"], HISTORY);
    assert!(capability["maxLimit"].as_u64().unwrap() >= 32);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_without_a_limit_still_replays_everything() {
    let server = Server::offline().await;
    server.seed("plain", &conversation(5));
    let mut client = Client::connect(&server).await;
    let (response, replay) = client.load(&server, "plain", json!({})).await;
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(replay.len(), 10);
    assert_eq!(labels(&replay)[0], "user:question 0");
    assert!(
        response["result"]["_meta"].get("history").is_none(),
        "a client that asked for no limit is told nothing new: {response}"
    );
    assert_eq!(response["result"]["_meta"]["messageCount"], 11);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limited_load_replays_only_the_end_and_pages_reach_the_beginning() {
    let server = Server::offline().await;
    server.seed("long", &conversation(12));
    server.seed("long-again", &conversation(12));
    let mut client = Client::connect(&server).await;

    // What a client without a limit sees: the reference the pages must add up to.
    let (_, everything) = client.load(&server, "long-again", json!({})).await;
    assert_eq!(everything.len(), 24);

    let (response, tail) = client.load(&server, "long", json!({ LIMIT: 4 })).await;
    let history = &response["result"]["_meta"]["history"];
    assert_eq!(
        labels(&tail),
        ["user:question 10", "agent:answer 10", "user:question 11", "agent:answer 11"]
    );
    assert_eq!(history["hasMore"], true, "{response}");
    assert_eq!(history["returned"], 4);
    assert_eq!(history["total"], 25);
    assert!(history["cursor"]["digest"].is_string() && history["cursor"]["ts"].is_string());
    assert_eq!(
        response["result"]["_meta"]["messageCount"], 25,
        "the count is of the whole session"
    );

    // Walk back a page at a time. Pages come in the response, never as notifications.
    let mut collected = tail;
    let mut cursor = history["cursor"].clone();
    let mut pages = 0;
    loop {
        let id = client
            .send(HISTORY, json!({ "sessionId": "long", "before": cursor, "limit": 6 }))
            .await;
        let (page, stray) = client.until_response(id).await;
        assert!(page.get("error").is_none(), "{page}");
        assert!(history_updates(&stray, "long").is_empty(), "a page is not sent as updates");
        assert_eq!(page["result"]["sessionId"], "long");
        let mut updates = page_updates(&page);
        assert!(!updates.is_empty());
        updates.append(&mut collected);
        collected = updates;
        pages += 1;
        if page["result"]["hasMore"] == false {
            break;
        }
        cursor = page["result"]["cursor"].clone();
        assert!(pages < 20, "paging does not end");
    }
    assert_eq!(pages, 4, "20 more messages and the system prompt, six at a time");
    assert_eq!(labels(&collected), labels(&everything));
    // Pages also say when each message was recorded; a full replay does not.
    for update in &mut collected {
        let meta = update.as_object_mut().and_then(|u| u.remove("_meta"));
        let at = meta.as_ref().and_then(|m| m["cc.leafai/timestamp"].as_str());
        assert!(
            at.is_some_and(|at| chrono::DateTime::parse_from_rfc3339(at).is_ok()),
            "a paged message carries when it was recorded: {update}"
        );
    }
    assert_eq!(collected, everything, "a page renders a message exactly as a full replay does");
    assert!(history_updates(&client.drain().await, "long").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_never_starts_inside_a_tool_call() {
    let server = Server::offline().await;
    let messages = vec![
        system(),
        user("run it"),
        call("c1", "shell_exec"),
        result("c1", "shell_exec"),
        assistant("done"),
    ];
    server.seed("tools", &messages);
    let mut client = Client::connect(&server).await;

    // The last two messages start on the result; its call comes with it.
    let (response, tail) = client.load(&server, "tools", json!({ LIMIT: 2 })).await;
    assert_eq!(labels(&tail), ["call:c1", "done:c1", "agent:done"]);
    let history = &response["result"]["_meta"]["history"];
    assert_eq!(history["returned"], 3);
    assert_eq!(history["hasMore"], true);
    assert_eq!(tail[1]["status"], "completed");
    assert_eq!(tail[1]["rawOutput"], "out c1");

    let page = client.page("tools", &history["cursor"], 10).await;
    assert_eq!(labels(&page_updates(&page)), ["user:run it"]);
    assert_eq!(page["result"]["hasMore"], false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_shows_what_a_script_called_and_the_file_changes_made() {
    let server = Server::offline().await;
    let messages = vec![
        system(),
        user("write then script"),
        call("w1", "file_write"),
        result("w1", "file_write"),
        call("s1", "code_exec"),
        result("s1", "code_exec"),
        assistant("all done"),
        user("thanks"),
        assistant("welcome"),
    ];
    let dir = server.seed("scripted", &messages);
    append_lines(
        &dir.join("changes.jsonl"),
        &[json!({ "toolCallId": "w1", "path": "/tmp/a.txt", "old": "before", "new": "after" })],
    );
    append_lines(
        &dir.join("trajectory.jsonl"),
        &[
            json!({ "type": "tool_use", "timestamp": "t", "tool_name": "file_write",
                    "arguments": {}, "tool_call_id": "w1" }),
            json!({ "type": "tool_use", "timestamp": "t", "tool_name": "file_read",
                    "arguments": { "path": "x" }, "tool_call_id": "s1.0",
                    "parent_tool_call_id": "s1" }),
            json!({ "type": "tool_result", "timestamp": "t", "tool_name": "file_read",
                    "content": "body", "is_error": false, "tool_call_id": "s1.0",
                    "parent_tool_call_id": "s1" }),
        ],
    );
    let mut client = Client::connect(&server).await;

    let (response, tail) = client.load(&server, "scripted", json!({ LIMIT: 2 })).await;
    assert_eq!(labels(&tail), ["user:thanks", "agent:welcome"]);

    let cursor = &response["result"]["_meta"]["history"]["cursor"];
    let page = client.page("scripted", cursor, 5).await;
    let updates = page_updates(&page);
    assert_eq!(
        labels(&updates),
        ["call:w1", "done:w1", "call:s1", "call:s1.0", "done:s1.0", "done:s1", "agent:all done"]
    );
    let diff = &updates[1]["content"][0];
    assert_eq!(diff["type"], "diff", "{}", updates[1]);
    assert_eq!(diff["oldText"], "before");
    assert_eq!(diff["newText"], "after");
    assert_eq!(updates[3]["_meta"]["parentToolCallId"], "s1");
    assert_eq!(updates[4]["_meta"]["parentToolCallId"], "s1");
    assert_eq!(updates[4]["rawOutput"], "body");
    assert!(updates[5]["_meta"].get("parentToolCallId").is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loading_again_since_a_cursor_brings_back_everything_that_was_shown() {
    let server = Server::offline().await;
    server.seed("again", &conversation(10));
    let mut client = Client::connect(&server).await;

    let (first, _) = client.load(&server, "again", json!({ LIMIT: 2 })).await;
    let newest = first["result"]["_meta"]["history"]["cursor"].clone();
    // The user scrolled back one page: the oldest message on screen is now this page's first.
    let older = client.page("again", &newest, 4).await["result"]["cursor"].clone();

    let (again, replay) = client.load(&server, "again", json!({ LIMIT: 2, SINCE: older })).await;
    assert_eq!(replay.len(), 6, "the two newest and the four scrolled back to");
    assert_eq!(labels(&replay)[0], "user:question 7");
    assert_eq!(again["result"]["_meta"]["history"]["cursor"], older);
    assert_eq!(again["result"]["_meta"]["history"]["hasMore"], true);

    // A cursor for a message that is not there falls back to the newest page.
    let gone = json!({ "index": 3, "ts": "2020-01-01T00:00:00Z", "digest": "00" });
    let (_, fallback) = client.load(&server, "again", json!({ LIMIT: 2, SINCE: gone })).await;
    assert_eq!(fallback.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_that_cannot_be_served_say_why() {
    let server = Server::offline().await;
    server.seed("mine", &conversation(4));
    let mut client = Client::connect(&server).await;
    let cwd = server.cwd();

    // A limit that is not a positive whole number refuses the load outright.
    for bad in [json!(0), json!(-3), json!("32"), json!(2.5)] {
        let params =
            json!({ "sessionId": "mine", "cwd": cwd, "mcpServers": [], "_meta": { LIMIT: bad } });
        let response = client.call("session/load", params).await;
        assert_eq!(response["error"]["code"], -32602, "{response}");
        assert!(response["error"]["data"].as_str().unwrap().contains(LIMIT), "{response}");
    }

    // A session this connection has not loaded has no history to page, saved or not.
    let cursor = json!({ "index": 0, "ts": "2026-01-01T00:00:00Z", "digest": "00" });
    for session in ["mine", "no-such-session"] {
        let response = client.page(session, &cursor, 4).await;
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }
    let list =
        client.call("session/list", json!({ "_meta": { "cc.leafai/sessionPoll": true } })).await;
    let mine =
        list["result"]["sessions"].as_array().unwrap().iter().find(|s| s["sessionId"] == "mine");
    assert_eq!(mine.unwrap()["_meta"]["active"], false, "asking for a page restores nothing");

    let (loaded, _) = client.load(&server, "mine", json!({ LIMIT: 2 })).await;
    let real = loaded["result"]["_meta"]["history"]["cursor"].clone();

    // Another connection that never loaded it is refused too.
    let mut other = Client::connect(&server).await;
    // (No login here, so the session is this user's as well: what is missing is the load.)
    let refused = other.page("mine", &real, 4).await;
    assert_eq!(refused["error"]["code"], -32602, "{refused}");

    let unknown = client.page("mine", &cursor, 4).await;
    assert_eq!(unknown["error"]["data"]["reason"], "cursor_not_found", "{unknown}");

    let malformed = [
        json!({ "before": real, "limit": 4 }),
        json!({ "sessionId": "mine", "before": "yesterday" }),
        json!({ "sessionId": "mine", "before": real, "limit": 0 }),
    ];
    for params in malformed {
        let response = client.call(HISTORY, params).await;
        assert_eq!(response["error"]["code"], -32602, "{response}");
    }

    // No cursor is the newest page; no limit is a default one.
    let newest = client.call(HISTORY, json!({ "sessionId": "mine" })).await;
    assert_eq!(page_updates(&newest).len(), 8, "{newest}");
    assert_eq!(newest["result"]["hasMore"], false);
}

/// ACP reserves names without a leading underscore, so every method drift adds must have one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drifts_own_methods_answer_to_their_prefixed_names() {
    let server = Server::offline().await;
    let mut client = Client::connect(&server).await;
    let session = new_session(&mut client, &server).await;
    for method in ["provider/list", "session/plan", "workspace/inventory", "project/list"] {
        let name = format!("_cc.leafai/{method}");
        let answer = client.call(&name, json!({ "sessionId": session })).await;
        assert!(answer.get("error").is_none(), "{name}: {answer}");
    }
}

#[test]
fn no_method_drift_adds_is_named_as_if_it_were_part_of_the_protocol() {
    // In the protocol's own vocabulary, though handled by drift's extension dispatch.
    const OF_THE_PROTOCOL: &[&str] = &["session/set_model"];
    let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut checked = 0;
    for file in std::fs::read_dir(sources).unwrap().map(|entry| entry.unwrap().path()) {
        if file.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap();
        for declaration in text.split("const ").skip(1) {
            let Some((name, rest)) = declaration.split_once(": &str =") else { continue };
            if !name.ends_with("_METHOD") || name.contains(char::is_whitespace) {
                continue;
            }
            let value = rest.split('"').nth(1).unwrap();
            let ok = value.starts_with("_cc.leafai/") || OF_THE_PROTOCOL.contains(&value);
            assert!(ok, "{}: {name} = {value:?} needs the _cc.leafai/ prefix", file.display());
            checked += 1;
        }
    }
    assert!(checked > 30, "found only {checked} method names: has the declaration style changed?");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_for_an_unknown_method_is_refused_and_a_notification_is_ignored() {
    let server = Server::offline().await;
    let mut client = Client::connect(&server).await;
    let session = new_session(&mut client, &server).await;
    for method in ["provider/list", "_cc.leafai/no/such_method", "nonsense"] {
        for params in [json!({}), json!({ "sessionId": session })] {
            let id = client.send(method, params).await;
            let answer = timeout(Duration::from_secs(5), client.until_response(id)).await;
            let (response, _) = answer.unwrap_or_else(|_| panic!("{method} was never answered"));
            assert_eq!(response["error"]["code"], -32601, "{response}");
            assert_eq!(response["error"]["data"], method, "{response}");
        }
    }

    // Nothing may be sent back for a notification, and the connection goes on.
    let notification = json!({ "jsonrpc": "2.0", "method": "_cc.leafai/no/such_notification",
                               "params": { "sessionId": session } });
    client.ws.send(Message::text(notification.to_string())).await.unwrap();
    let id = client.send("session/list", json!({})).await;
    let (list, before) = client.until_response(id).await;
    assert!(list.get("error").is_none(), "{list}");
    assert!(before.iter().all(|frame| frame.get("error").is_none()), "{before:?}");
}

/// A session large enough that restoring and replaying it takes a while.
fn long_history(messages: usize) -> Vec<Value> {
    let filler = "lorem ipsum dolor sit amet ".repeat(40);
    let mut history = vec![system()];
    for i in 0..messages / 2 {
        history.push(user(&format!("q{i} {filler}")));
        history.push(assistant(&format!("a{i} {filler}")));
    }
    history
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_load_does_not_hold_up_another_session_on_the_same_connection() {
    let server = Server::offline().await;
    server.seed("huge", &long_history(6000));
    server.seed("tiny", &conversation(1));
    let mut client = Client::connect(&server).await;
    let cwd = server.cwd();

    // Sent back to back, as a client opening several sessions does.
    let huge = client
        .send("session/load", json!({ "sessionId": "huge", "cwd": cwd, "mcpServers": [] }))
        .await;
    let tiny = client
        .send("session/load", json!({ "sessionId": "tiny", "cwd": cwd, "mcpServers": [] }))
        .await;

    let mut huge_updates = 0;
    let mut huge_updates_before_tiny_answered = None;
    let mut huge_answered = false;
    while huge_updates < 6000 || !huge_answered || huge_updates_before_tiny_answered.is_none() {
        let frame = client.frame().await;
        if frame.get("id") == Some(&json!(tiny)) {
            assert!(frame.get("error").is_none(), "{frame}");
            huge_updates_before_tiny_answered = Some(huge_updates);
        } else if frame.get("id") == Some(&json!(huge)) {
            huge_answered = true;
        } else if frame["params"]["sessionId"] == "huge"
            && frame["params"]["update"]["sessionUpdate"] != "available_commands_update"
        {
            huge_updates += 1;
        }
    }
    let waited_for = huge_updates_before_tiny_answered.unwrap();
    assert!(
        waited_for < 6000,
        "the small session was answered only after all {waited_for} updates of the large one"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_prompt_sent_right_behind_a_load_starts_after_its_replay() {
    let llm = MockServer::start().await;
    let reply = json!({
        "id": "chatcmpl-e2e", "object": "chat.completion", "created": 0, "model": "gpt-4o-mini",
        "choices": [{ "index": 0, "finish_reason": "stop",
                      "message": { "role": "assistant", "content": "LIVE_REPLY", "tool_calls": null } }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply))
        .mount(&llm)
        .await;
    let server = Server::start(&llm.uri()).await;
    server.seed("ordered", &long_history(1500));
    let mut client = Client::connect(&server).await;

    // Not waiting for the load: the prompt is on the wire before the replay has begun.
    client
        .send(
            "session/load",
            json!({ "sessionId": "ordered", "cwd": server.cwd(), "mcpServers": [] }),
        )
        .await;
    let prompt = client
        .send(
            "session/prompt",
            json!({ "sessionId": "ordered", "prompt": [{ "type": "text", "text": "LIVE_PROMPT" }] }),
        )
        .await;
    let (response, before) = client.until_response(prompt).await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");

    let seen = labels(&history_updates(&before, "ordered"));
    let live = seen.iter().position(|l| l.contains("LIVE_REPLY")).expect("the reply was streamed");
    let replayed =
        seen.iter().filter(|l| l.starts_with("user:q") || l.starts_with("agent:a")).count();
    assert_eq!(replayed, 1500, "the whole history was replayed");
    let last_replayed =
        seen.iter().rposition(|l| l.starts_with("user:q") || l.starts_with("agent:a")).unwrap();
    assert!(last_replayed < live, "the turn's output landed inside the replay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_close_sent_right_behind_a_load_still_closes_the_session() {
    let server = Server::offline().await;
    server.seed("brief", &long_history(1500));
    let mut client = Client::connect(&server).await;

    client
        .send(
            "session/load",
            json!({ "sessionId": "brief", "cwd": server.cwd(), "mcpServers": [] }),
        )
        .await;
    let close = client.send("session/close", json!({ "sessionId": "brief" })).await;
    let (closed, _) = client.until_response(close).await;
    assert!(closed.get("error").is_none(), "{closed}");

    let list =
        client.call("session/list", json!({ "_meta": { "cc.leafai/sessionPoll": true } })).await;
    let entry =
        list["result"]["sessions"].as_array().unwrap().iter().find(|s| s["sessionId"] == "brief");
    assert_eq!(
        entry.unwrap()["_meta"]["active"],
        false,
        "the close ran after the load, not before"
    );
}

// ---- one connection, several sessions -----------------------------------------------

/// Ending a session takes two seconds.
const SLOW_END: &str = "hooks:\n  SessionEnd:\n    - hooks:\n        - command: \"sleep 2\"\n";
const OFFLINE: &str = "http://127.0.0.1:9/v1";

/// Sends `set_mode` for `session` and asserts it is answered before the request `slow`.
async fn answered_before(client: &mut Client, slow: i64, session: &str) {
    let quick =
        client.send("session/set_mode", json!({ "sessionId": session, "modeId": "plan" })).await;
    let (response, before) = client.until_response(quick).await;
    assert!(response.get("error").is_none(), "{response}");
    assert!(
        !before.iter().any(|f| f.get("id") == Some(&json!(slow)) && f.get("method").is_none()),
        "another session's request was answered only after the slow one"
    );
}

async fn new_session(client: &mut Client, server: &Server) -> String {
    let params = json!({ "cwd": server.cwd(), "mcpServers": [] });
    client.call("session/new", params).await["result"]["sessionId"].as_str().unwrap().to_string()
}

async fn is_active(client: &mut Client, session: &str) -> bool {
    let poll = json!({ "_meta": { "cc.leafai/sessionPoll": true } });
    let list = client.call("session/list", poll).await;
    let sessions = list["result"]["sessions"].as_array().unwrap();
    sessions.iter().any(|s| s["sessionId"] == session && s["_meta"]["active"] == true)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_one_session_does_not_hold_up_another() {
    let server = Server::start_with_hooks(OFFLINE, Some(SLOW_END)).await;
    let mut client = Client::connect(&server).await;
    let closing = new_session(&mut client, &server).await;
    let other = new_session(&mut client, &server).await;

    let close = client.send("session/close", json!({ "sessionId": closing })).await;
    answered_before(&mut client, close, &other).await;
    let (closed, _) = client.until_response(close).await;
    assert!(closed.get("error").is_none(), "{closed}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creating_a_session_with_a_slow_mcp_server_does_not_hold_up_another() {
    let server = Server::offline().await;
    let mut client = Client::connect(&server).await;
    let other = new_session(&mut client, &server).await;

    let slow =
        json!({ "name": "slow", "command": "/bin/sh", "args": ["-c", "sleep 2"], "env": [] });
    let create =
        client.send("session/new", json!({ "cwd": server.cwd(), "mcpServers": [slow] })).await;
    answered_before(&mut client, create, &other).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_waiting_for_its_sessions_load_does_not_hold_up_another_session() {
    let server = Server::offline().await;
    server.seed("huge", &long_history(6000));
    let mut client = Client::connect(&server).await;
    let other = new_session(&mut client, &server).await;

    let load = json!({ "sessionId": "huge", "cwd": server.cwd(), "mcpServers": [] });
    client.send("session/load", load).await;
    let behind = client.send("_cc.leafai/provider/list", json!({ "sessionId": "huge" })).await;
    answered_before(&mut client, behind, &other).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_for_one_session_still_run_in_the_order_they_were_sent() {
    let server = Server::start_with_hooks(OFFLINE, Some(SLOW_END)).await;
    let mut client = Client::connect(&server).await;
    let session = new_session(&mut client, &server).await;

    // Behind a slow close: the prompt opens the session again. Taken out of turn it would be
    // refused ("session is closing") or thrown away with the closing session's queue.
    let close = client.send("session/close", json!({ "sessionId": session })).await;
    let prompt = json!({ "sessionId": session, "prompt": [{ "type": "text", "text": "/mode" }] });
    let prompt = client.send("session/prompt", prompt).await;
    let (answer, before) = client.until_response(prompt).await;
    assert_eq!(answer["result"]["stopReason"], "end_turn", "{answer}");
    assert!(before.iter().any(|f| f.get("id") == Some(&json!(close))), "the close came first");
    assert!(is_active(&mut client, &session).await);
}

/// Sends a slow `session/close`, ends the connection with `disconnect` while it is running,
/// and asserts that it is carried out all the same.
async fn close_outlives_the_connection(disconnect: impl AsyncFnOnce(WsStream)) {
    let server = Server::start_with_hooks(OFFLINE, Some(SLOW_END)).await;
    let mut client = Client::connect(&server).await;
    let session = new_session(&mut client, &server).await;
    let other = new_session(&mut client, &server).await;
    client.send("session/close", json!({ "sessionId": session })).await;
    // Answered, so the server has read the close too: a reset can discard what it has not.
    let mode = json!({ "sessionId": other, "modeId": "plan" });
    client.call("session/set_mode", mode).await;
    disconnect(client.ws).await;

    let mut observer = Client::connect(&server).await;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while is_active(&mut observer, &session).await {
        assert!(std::time::Instant::now() < deadline, "the close was dropped with the connection");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_already_sent_is_carried_out_when_the_client_disconnects() {
    close_outlives_the_connection(async |mut ws| {
        ws.close(None).await.expect("close the socket");
        while let Some(Ok(_)) = ws.next().await {}
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_already_sent_is_carried_out_when_the_connection_is_reset() {
    close_outlives_the_connection(async |ws| {
        let tokio_tungstenite::MaybeTlsStream::Plain(tcp) = ws.get_ref() else {
            panic!("a plain connection")
        };
        #[allow(deprecated)] // Zero does not block on drop: it resets the connection.
        tcp.set_linger(Some(Duration::ZERO)).unwrap();
        drop(ws);
    })
    .await;
}

// ---- going on after a lost connection -------------------------------------------------

const INLINE: &str = "cc.leafai/historyInline";
const AFTER: &str = "cc.leafai/historyAfter";

/// Loads `session` with its messages in the response, and returns `_meta.history`.
async fn load_inline(client: &mut Client, server: &Server, session: &str, after: Value) -> Value {
    let meta = json!({ LIMIT: 4, INLINE: true, AFTER: after });
    let params =
        json!({ "sessionId": session, "cwd": server.cwd(), "mcpServers": [], "_meta": meta });
    let id = client.send("session/load", params).await;
    let (response, before) = client.until_response(id).await;
    assert!(response.get("error").is_none(), "{response}");
    assert!(history_updates(&before, session).is_empty(), "nothing is streamed as well");
    response["result"]["_meta"]["history"].clone()
}

fn inline_labels(history: &Value) -> Vec<String> {
    labels(history["updates"].as_array().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_load_goes_on_after_the_message_a_client_names() {
    let server = Server::offline().await;
    server.seed("cut", &conversation(12));
    let mut client = Client::connect(&server).await;

    let first = load_inline(&mut client, &server, "cut", Value::Null).await;
    assert_eq!(first["resumed"], false);
    assert_eq!(first["hasMore"], true);
    let newest = ["user:question 10", "agent:answer 10", "user:question 11", "agent:answer 11"];
    assert_eq!(inline_labels(&first), newest);

    let nothing = load_inline(&mut client, &server, "cut", first["end"].clone()).await;
    assert_eq!((&nothing["resumed"], &nothing["returned"]), (&json!(true), &json!(0)));
    assert_eq!(nothing["end"], first["end"]);

    // More than the limit: all of what was missed, not the newest four.
    let page = client.page("cut", &first["cursor"], 6).await;
    let missed = load_inline(&mut client, &server, "cut", page["result"]["cursor"].clone()).await;
    assert_eq!(missed["resumed"], true);
    assert_eq!(missed["returned"], 9);
    assert_eq!(inline_labels(&missed)[0], "agent:answer 7");

    // The message is gone (compacted away): the newest page, and it says so.
    let gone = json!({ "index": 3, "ts": "2020-01-01T00:00:00Z", "digest": "00" });
    let fallback = load_inline(&mut client, &server, "cut", gone).await;
    assert_eq!(fallback["resumed"], false);
    assert_eq!(inline_labels(&fallback), newest);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_asks_is_told_where_to_go_on_from() {
    let llm = MockServer::start().await;
    let reply = json!({
        "id": "x", "object": "chat.completion", "created": 0, "model": "gpt-4o-mini",
        "choices": [{ "index": 0, "finish_reason": "stop",
                      "message": { "role": "assistant", "content": "REPLY", "tool_calls": null } }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    });
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(reply))
        .mount(&llm)
        .await;
    let server = Server::start(&llm.uri()).await;
    let checkpoints = |frames: &[Value]| -> Vec<Value> {
        let ours = |f: &&Value| f["method"] == "_cc.leafai/session/checkpoint";
        frames.iter().filter(ours).map(|f| f["params"]["cursor"].clone()).collect()
    };
    let prompt = |session: &str, text: &str| json!({ "sessionId": session, "prompt": [{ "type": "text", "text": text }] });

    let mut plain = Client::connect(&server).await;
    let session = new_session(&mut plain, &server).await;
    let id = plain.send("session/prompt", prompt(&session, "one")).await;
    let (_, frames) = plain.until_response(id).await;
    assert!(checkpoints(&frames).is_empty(), "a client that did not ask is told nothing new");

    let mut asking = Client::connect(&server).await;
    let init = json!({ "protocolVersion": 1, "clientCapabilities": {},
                       "_meta": { "cc.leafai/historyCheckpoints": true } });
    asking.call("initialize", init).await;
    let id = asking.send("session/prompt", prompt(&session, "two")).await;
    let (_, frames) = asking.until_response(id).await;
    let told = checkpoints(&frames);
    assert_eq!(told.len(), 2, "once with the prompt taken, once with the turn over: {frames:?}");
    let last_text = frames.iter().rposition(|f| label(&f["params"]["update"]) == "agent:REPLY");
    let last_told = frames.iter().rposition(|f| f["method"] == "_cc.leafai/session/checkpoint");
    assert!(last_text.unwrap() < last_told.unwrap(), "told only once the reply was sent");

    let missed = load_inline(&mut asking, &server, &session, told[0].clone()).await;
    assert_eq!(inline_labels(&missed), ["agent:REPLY"]);
    let missed = load_inline(&mut asking, &server, &session, told[1].clone()).await;
    assert_eq!((&missed["resumed"], &missed["returned"]), (&json!(true), &json!(0)));
}
