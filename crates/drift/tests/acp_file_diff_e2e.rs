//! Binary-level end-to-end tests for file diffs on tool-call updates.
//!
//! A real `drift acp` process, a mock LLM that edits files, and a real client
//! reading the frames. These check what a client actually depends on: that a
//! completed `file_write` / `file_edit` / `file_append` carries a `diff`
//! content block with the exact before/after text, that what the model was
//! given (`rawOutput`) is untouched, that oversized files degrade to a size
//! note, and that a reloaded session shows the same diff.

use std::process::Stdio;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const READ_TIMEOUT: Duration = Duration::from_secs(30);

fn completion(content: &str) -> Value {
    json!({"id":"c","object":"chat.completion","created":0,"model":"m",
        "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant",
        "content":content,"tool_calls":null,"tool_call_id":null}}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
}

fn tool_call(call_id: &str, tool: &str, args: &Value) -> Value {
    json!({"id":"c","object":"chat.completion","created":0,"model":"m",
        "choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant",
        "content":null,"tool_calls":[{"id":call_id,"type":"function",
        "function":{"name":tool,"arguments":args.to_string()}}]}}],
        "usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}})
}

/// A mock LLM that makes exactly one tool call and then answers `DONE`.
async fn one_call_llm(call_id: &str, tool: &str, args: &Value) -> MockServer {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(body_string_contains(call_id))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion("DONE")))
        .with_priority(1)
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(tool_call(call_id, tool, args)))
        .mount(&mock)
        .await;
    mock
}

/// Diffs are off unless configured, so these tests (which are about the diffs)
/// switch them on, unless `extra` sets `emit_file_diffs` itself.
fn write_config(home: &std::path::Path, base_url: &str, extra: &str) {
    let diffs = if extra.contains("emit_file_diffs") { "" } else { "emit_file_diffs: true\n" };
    write_config_raw(home, base_url, &format!("{diffs}{extra}"));
}

/// The config exactly as given: no diffs setting unless `top` has one.
fn write_config_raw(home: &std::path::Path, base_url: &str, top: &str) {
    let dir = home.join(".drift");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        format!(
            "{top}default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    \
             model: m\n    api_key: k\n    base_url: {base_url}\n\
             permissions:\n  mode: bypass\n"
        ),
    )
    .unwrap();
}

struct Client {
    /// Held only so `kill_on_drop` ends the process when the client goes away.
    _child: Child,
    stdin: ChildStdin,
    out: BufReader<ChildStdout>,
    seen: Vec<Value>,
}

fn spawn(home: &std::path::Path, persist: bool) -> Client {
    let mut args = vec!["--log-level", "error", "acp", "--loop", "__e2e_none__"];
    if !persist {
        args.push("--no-session-persistence");
    }
    let mut child = Command::new(env!("CARGO_BIN_EXE_drift"))
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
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

    /// Reads until a frame satisfies `pred`, remembering every frame seen.
    async fn read_until<R>(&mut self, mut pred: impl FnMut(&Value) -> Option<R>) -> R {
        timeout(READ_TIMEOUT, async {
            loop {
                let mut line = String::new();
                if self.out.read_line(&mut line).await.unwrap() == 0 {
                    panic!("drift closed stdout; frames so far: {:#?}", self.seen);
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

    async fn initialize(&mut self) {
        self.send(1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}})).await;
        self.read_until(|v| (v["id"] == json!(1)).then_some(())).await;
    }

    async fn new_session(&mut self, cwd: &str) -> String {
        self.send(2, "session/new", json!({"cwd":cwd,"mcpServers":[]})).await;
        self.read_until(|v| {
            (v["id"] == json!(2)).then(|| v["result"]["sessionId"].as_str().map(String::from))?
        })
        .await
    }

    /// Runs one prompt to completion and returns the completed `tool_call_update`
    /// for the first tool call.
    async fn prompt_and_get_completed_update(&mut self, session: &str) -> Value {
        self.send(
            3,
            "session/prompt",
            json!({"sessionId":session,
            "prompt":[{"type":"text","text":"do it"}]}),
        )
        .await;
        let update = self
            .read_until(|v| {
                let u = &v["params"]["update"];
                (v["method"] == "session/update"
                    && u["sessionUpdate"] == "tool_call_update"
                    && u["status"] == "completed")
                    .then(|| u.clone())
            })
            .await;
        self.read_until(|v| (v["id"] == json!(3)).then_some(())).await;
        update
    }
}

/// `rawOutput` as the model saw it: aisdk hands tool results back as a JSON-encoded
/// string, so parse it to look inside.
fn raw_output(update: &Value) -> Value {
    match &update["rawOutput"] {
        Value::String(s) => serde_json::from_str(s).unwrap_or(Value::String(s.clone())),
        other => other.clone(),
    }
}

fn diff_block(update: &Value) -> Option<Value> {
    update["content"].as_array()?.iter().find(|c| c["type"] == "diff").cloned()
}

fn text_block(update: &Value) -> Option<String> {
    update["content"]
        .as_array()?
        .iter()
        .find(|c| c["type"] == "content")
        .and_then(|c| c["content"]["text"].as_str().map(String::from))
}

// ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_write_over_an_existing_file_carries_a_diff_and_leaves_what_the_model_saw_alone() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("hello.txt");
    std::fs::write(&file, "old line\n").unwrap();
    let args = json!({"path": file, "content": "new line\n"});
    let mock = one_call_llm("call_w1", "file_write", &args).await;
    write_config(home.path(), &mock.uri(), "");

    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;

    let diff = diff_block(&update).expect("a diff content block");
    assert_eq!(diff["path"], json!(file.to_str().unwrap()));
    assert_eq!(diff["oldText"], "old line\n");
    assert_eq!(diff["newText"], "new line\n");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "new line\n", "the write really happened");

    // What the model was given is exactly the tool's own result.
    let raw = raw_output(&update);
    assert_eq!(raw["bytes_written"], 9);
    assert_eq!(
        raw.as_object().map(|o| o.len()),
        Some(2),
        "only the tool's own fields (path, bytes_written), nothing about the diff: {raw}"
    );
    let text = text_block(&update).expect("the text block is still there");
    assert!(text.contains("bytes_written"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_diff_content_comes_before_the_text_so_a_client_that_shows_only_the_first_shows_the_diff()
 {
    let home = TempDir::new().unwrap();
    let args = json!({"path": home.path().join("n.txt"), "content": "x"});
    let mock = one_call_llm("call_w2", "file_write", &args).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;
    assert_eq!(update["content"][0]["type"], "diff");
    assert_eq!(update["content"][1]["type"], "content");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creating_a_file_has_no_old_text() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("sub/created.txt");
    let args = json!({"path": file, "content": "fresh\n"});
    let mock = one_call_llm("call_w3", "file_write", &args).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;
    let diff = diff_block(&update).expect("a diff content block");
    assert!(diff.get("oldText").is_none() || diff["oldText"].is_null(), "{diff}");
    assert_eq!(diff["newText"], "fresh\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_edit_reports_the_whole_file_before_and_after() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("code.rs");
    std::fs::write(&file, "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();
    let args = json!({"path": file, "old_string": "fn b() {}", "new_string": "fn b() { 1 }"});
    let mock = one_call_llm("call_e1", "file_edit", &args).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;
    let diff = diff_block(&update).expect("a diff content block");
    assert_eq!(diff["oldText"], "fn a() {}\nfn b() {}\nfn c() {}\n");
    assert_eq!(diff["newText"], "fn a() {}\nfn b() { 1 }\nfn c() {}\n");
    assert_eq!(raw_output(&update)["mode"], "pattern");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn file_append_reports_the_file_before_and_after() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("log.txt");
    std::fs::write(&file, "one\n").unwrap();
    let args = json!({"path": file, "content": "two\n"});
    let mock = one_call_llm("call_a1", "file_append", &args).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;
    let diff = diff_block(&update).expect("a diff content block");
    assert_eq!(diff["oldText"], "one\n");
    assert_eq!(diff["newText"], "one\ntwo\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_too_large_to_diff_says_so_instead_of_sending_it() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("big.txt");
    let big = "x".repeat(300 * 1024);
    let args = json!({"path": file, "content": big});
    let mock = one_call_llm("call_big", "file_write", &args).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;
    assert!(diff_block(&update).is_none(), "no 300 KB of text on the wire");
    let meta = &update["_meta"]["diff"];
    assert_eq!(meta["truncated"], true);
    assert_eq!(meta["newBytes"], 300 * 1024);
    assert_eq!(meta["path"], json!(file.to_str().unwrap()));
    assert_eq!(
        std::fs::read_to_string(&file).unwrap().len(),
        300 * 1024,
        "the write still happened"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_edit_carries_no_diff() {
    // On this path aisdk turns a tool failure into an `Error: ...` string result,
    // so the update's status is `completed` -- the wire has always said so. What
    // matters here is that no diff is attached to something that changed nothing.
    let home = TempDir::new().unwrap();
    let file = home.path().join("f.txt");
    std::fs::write(&file, "content\n").unwrap();
    let args = json!({"path": file, "old_string": "absent", "new_string": "x"});
    let mock = one_call_llm("call_fail", "file_edit", &args).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;
    assert!(text_block(&update).unwrap().starts_with("Error:"), "this really was a failure");
    assert!(diff_block(&update).is_none(), "a failed edit must not show a diff");
    assert!(update["_meta"].get("diff").is_none());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "content\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tools_that_do_not_modify_files_get_no_diff() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("r.txt");
    std::fs::write(&file, "read me\n").unwrap();
    let args = json!({"path": file, "start_line": 1, "end_line": 1});
    let mock = one_call_llm("call_r", "file_read", &args).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;
    assert!(diff_block(&update).is_none());
    assert_eq!(update["content"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn turning_the_feature_off_restores_the_old_wire_exactly() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("o.txt");
    std::fs::write(&file, "before\n").unwrap();
    let args = json!({"path": file, "content": "after\n"});
    let mock = one_call_llm("call_off", "file_write", &args).await;
    write_config_raw(home.path(), &mock.uri(), "emit_file_diffs: false\n");

    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;
    assert!(diff_block(&update).is_none(), "disabled: no diff content");
    assert_eq!(update["content"].as_array().unwrap().len(), 1, "just the text block, as before");
    assert!(update["_meta"].get("diff").is_none());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "after\n", "the tool itself is unaffected");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reloaded_session_replays_the_same_diff() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("replay.txt");
    std::fs::write(&file, "v1\n").unwrap();
    let args = json!({"path": file, "content": "v2\n"});
    let mock = one_call_llm("call_replay", "file_write", &args).await;
    write_config(home.path(), &mock.uri(), "");
    let cwd = home.path().to_str().unwrap().to_string();

    let session = {
        let mut c = spawn(home.path(), true);
        c.initialize().await;
        let session = c.new_session(&cwd).await;
        c.prompt_and_get_completed_update(&session).await;
        session
    }; // process exits: everything below comes from disk

    let mut c2 = spawn(home.path(), true);
    c2.initialize().await;
    c2.send(5, "session/load", json!({"sessionId":session,"cwd":cwd,"mcpServers":[]})).await;
    let replayed = c2
        .read_until(|v| {
            let u = &v["params"]["update"];
            (v["method"] == "session/update"
                && u["sessionUpdate"] == "tool_call_update"
                && u["status"] == "completed")
                .then(|| u.clone())
        })
        .await;
    let diff = diff_block(&replayed).expect("the diff must survive a reload");
    assert_eq!(diff["oldText"], "v1\n");
    assert_eq!(diff["newText"], "v2\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_changes_file_is_owner_only_and_kept_out_of_the_trajectory() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("p.txt");
    let args = json!({"path": file, "content": "secret-ish\n"});
    let mock = one_call_llm("call_perm", "file_write", &args).await;
    write_config(home.path(), &mock.uri(), "");
    let cwd = home.path().to_str().unwrap().to_string();
    let mut c = spawn(home.path(), true);
    c.initialize().await;
    let session = c.new_session(&cwd).await;
    c.prompt_and_get_completed_update(&session).await;
    drop(c);

    let found = walk(&home.path().join(".drift/sessions"))
        .into_iter()
        .find(|p| p.file_name().is_some_and(|n| n == "changes.jsonl"))
        .expect("changes.jsonl was written");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&found).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "holds file contents, so owner-only; mode {mode:o}");
    }
    let trajectory = found.parent().unwrap().join("trajectory.jsonl");
    let traj = std::fs::read_to_string(trajectory).unwrap_or_default();
    assert!(
        !traj.contains("secret-ish\\n\"") || !traj.contains("\"newText\""),
        "diff text leaked into the trajectory"
    );
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

/// The compatibility guarantee: with no `emit_file_diffs` setting, the stream is
/// the one clients saw before diffs existed, and no extra file is written.
#[tokio::test]
async fn with_nothing_configured_the_wire_and_the_session_directory_are_the_old_ones() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("u.txt");
    std::fs::write(&file, "before\n").unwrap();
    let args = json!({"path": file, "content": "after\n"});
    let mock = one_call_llm("call_unset", "file_write", &args).await;
    write_config_raw(home.path(), &mock.uri(), "");

    let mut c = spawn(home.path(), true);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;
    assert!(diff_block(&update).is_none(), "an unconfigured server must not send diff content");
    assert_eq!(update["content"].as_array().unwrap().len(), 1, "just the text block, as before");
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "after\n",
        "the write itself still happens"
    );

    let dirs: Vec<_> = walk(&home.path().join(".drift/sessions"));
    assert!(
        dirs.iter().any(|p| p.ends_with("messages.json")),
        "sessions are still persisted: {dirs:?}"
    );
    assert!(
        !dirs.iter().any(|p| p.ends_with("changes.jsonl")),
        "no changes.jsonl may appear when diffs are off: {dirs:?}"
    );
}

#[tokio::test]
async fn an_explicit_true_turns_diffs_on_for_a_stdio_server() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("e.txt");
    std::fs::write(&file, "before\n").unwrap();
    let args = json!({"path": file, "content": "after\n"});
    let mock = one_call_llm("call_on", "file_write", &args).await;
    write_config_raw(home.path(), &mock.uri(), "emit_file_diffs: true\n");

    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let update = c.prompt_and_get_completed_update(&session).await;
    assert!(diff_block(&update).is_some(), "an explicit true must enable diffs");
}

// ---------------------------------------------------------------------------
// Calls a `code_exec` script makes are reported like any other call.

/// A script that writes `file` through `tools.file_write` and then reads it back.
fn script_args(file: &std::path::Path, content: &str) -> Value {
    let source = format!(
        "await tools.file_write({{ path: {path}, content: {content} }}); \
         const r = await tools.file_read({{ path: {path}, start_line: 1, end_line: 5 }}); \
         text(r.content);",
        path = json!(file),
        content = json!(content),
    );
    json!({ "source": source })
}

impl Client {
    /// Runs one prompt to completion and returns every `session/update` it produced.
    async fn prompt_and_collect_updates(&mut self, session: &str) -> Vec<Value> {
        self.send(
            3,
            "session/prompt",
            json!({"sessionId":session,"prompt":[{"type":"text","text":"do it"}]}),
        )
        .await;
        self.read_until(|v| (v["id"] == json!(3)).then_some(())).await;
        self.seen
            .iter()
            .filter(|v| v["method"] == "session/update")
            .map(|v| v["params"]["update"].clone())
            .collect()
    }
}

fn updates_of<'a>(updates: &'a [Value], kind: &str, tool: &str) -> Vec<&'a Value> {
    updates
        .iter()
        .filter(|u| u["sessionUpdate"] == kind && u["_meta"]["toolName"] == tool)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_a_script_writes_shows_its_diff_nested_under_the_script_call() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("from_script.txt");
    std::fs::write(&file, "before\n").unwrap();
    let mock = one_call_llm("call_script1", "code_exec", &script_args(&file, "after\n")).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let updates = c.prompt_and_collect_updates(&session).await;

    let writes = updates_of(&updates, "tool_call_update", "file_write");
    assert_eq!(writes.len(), 1, "the inner write is announced once: {updates:#?}");
    let write = writes[0];
    let diff = diff_block(write).expect("the inner write carries its diff");
    assert_eq!(diff["oldText"], "before\n");
    assert_eq!(diff["newText"], "after\n");
    assert_eq!(write["_meta"]["parentToolCallId"], "call_script1");
    assert_eq!(write["toolCallId"], "call_script1.1");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "after\n");

    let started = updates_of(&updates, "tool_call", "file_write");
    assert_eq!(started.len(), 1);
    assert_eq!(started[0]["_meta"]["parentToolCallId"], "call_script1");

    let read = updates_of(&updates, "tool_call_update", "file_read");
    assert_eq!(read.len(), 1, "every inner call is reported, not only the writes");
    assert_eq!(read[0]["toolCallId"], "call_script1.2");
    assert!(diff_block(read[0]).is_none(), "a read has no diff");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_script_call_itself_is_not_nested_and_carries_no_diff() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("outer.txt");
    let mock = one_call_llm("call_script2", "code_exec", &script_args(&file, "x\n")).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let updates = c.prompt_and_collect_updates(&session).await;

    let outer = updates_of(&updates, "tool_call_update", "code_exec");
    assert_eq!(outer.len(), 1);
    assert!(outer[0]["_meta"].get("parentToolCallId").is_none(), "{}", outer[0]);
    assert!(diff_block(outer[0]).is_none(), "the diff belongs to the inner call, once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_inner_call_is_reported_failed_with_no_diff() {
    let home = TempDir::new().unwrap();
    let source = "try { await tools.file_edit({ path: '/nonexistent/zzz.txt', old_string: 'a', \
                  new_string: 'b' }); } catch (e) { text('caught'); }";
    let mock = one_call_llm("call_script3", "code_exec", &json!({ "source": source })).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let updates = c.prompt_and_collect_updates(&session).await;

    let edits = updates_of(&updates, "tool_call_update", "file_edit");
    assert_eq!(edits.len(), 1);
    assert_eq!(edits[0]["status"], "failed");
    assert!(diff_block(edits[0]).is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reloaded_session_replays_the_diff_of_a_file_a_script_wrote() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("replay_script.txt");
    std::fs::write(&file, "v1\n").unwrap();
    let mock = one_call_llm("call_script4", "code_exec", &script_args(&file, "v2\n")).await;
    write_config(home.path(), &mock.uri(), "");
    let cwd = home.path().to_str().unwrap().to_string();

    {
        let mut c = spawn(home.path(), true);
        c.initialize().await;
        let session = c.new_session(&cwd).await;
        c.prompt_and_collect_updates(&session).await;
    }

    let found = walk(&home.path().join(".drift/sessions"))
        .into_iter()
        .find(|p| p.file_name().is_some_and(|n| n == "changes.jsonl"))
        .expect("the inner write was persisted to changes.jsonl");
    let changes = std::fs::read_to_string(&found).unwrap();
    assert!(changes.contains("call_script4.1"), "keyed by the inner call's id: {changes}");

    let trajectory =
        std::fs::read_to_string(found.parent().unwrap().join("trajectory.jsonl")).unwrap();
    let inner: Vec<Value> = trajectory
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["parent_tool_call_id"] == "call_script4")
        .collect();
    let kinds: Vec<_> = inner.iter().map(|e| format!("{}:{}", e["type"], e["tool_name"])).collect();
    assert_eq!(
        kinds,
        [
            r#""tool_use":"file_write""#,
            r#""tool_result":"file_write""#,
            r#""tool_use":"file_read""#,
            r#""tool_result":"file_read""#
        ],
        "every inner call is in the trajectory, in order, tagged with its script: {trajectory}"
    );
    let outer: Vec<Value> = trajectory
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["tool_name"] == "code_exec")
        .collect();
    assert_eq!(outer.len(), 2, "the script's own use and result are still there");
    assert!(outer.iter().all(|e| e.get("parent_tool_call_id").is_none()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_the_model_sees_of_a_script_is_unchanged_by_the_reporting() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("model_view.txt");
    let mock = one_call_llm("call_script5", "code_exec", &script_args(&file, "hello\n")).await;
    write_config(home.path(), &mock.uri(), "");
    let mut c = spawn(home.path(), false);
    c.initialize().await;
    let session = c.new_session(home.path().to_str().unwrap()).await;
    let updates = c.prompt_and_collect_updates(&session).await;
    let outer = updates_of(&updates, "tool_call_update", "code_exec")[0];
    let raw = raw_output(outer);
    assert_eq!(raw["output"], "hello");
    assert_eq!(raw["tool_calls"], 2);
    assert_eq!(
        raw.as_object().map(|o| o.len()),
        Some(2),
        "output and tool_calls only, nothing about nesting or diffs: {raw}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_load_replays_the_calls_a_script_made_with_their_diffs() {
    let home = TempDir::new().unwrap();
    let file = home.path().join("load_script.txt");
    std::fs::write(&file, "v1\n").unwrap();
    let mock = one_call_llm("call_script6", "code_exec", &script_args(&file, "v2\n")).await;
    write_config(home.path(), &mock.uri(), "");
    let cwd = home.path().to_str().unwrap().to_string();
    let session = {
        let mut c = spawn(home.path(), true);
        c.initialize().await;
        let session = c.new_session(&cwd).await;
        c.prompt_and_collect_updates(&session).await;
        session
    };

    let mut c2 = spawn(home.path(), true);
    c2.initialize().await;
    c2.send(5, "session/load", json!({"sessionId":session,"cwd":cwd,"mcpServers":[]})).await;
    // Replay is sent in history order, so the script's own completion is its last update.
    c2.read_until(|v| {
        let u = &v["params"]["update"];
        (v["method"] == "session/update"
            && u["sessionUpdate"] == "tool_call_update"
            && u["_meta"]["toolName"] == "code_exec")
            .then_some(())
    })
    .await;
    let replayed: Vec<Value> = c2
        .seen
        .iter()
        .filter(|v| v["method"] == "session/update")
        .map(|v| v["params"]["update"].clone())
        .collect();

    let writes = updates_of(&replayed, "tool_call_update", "file_write");
    assert_eq!(writes.len(), 1, "the inner write is replayed: {replayed:#?}");
    let diff = diff_block(writes[0]).expect("and so is its diff");
    assert_eq!(diff["oldText"], "v1\n");
    assert_eq!(diff["newText"], "v2\n");
    assert_eq!(writes[0]["_meta"]["parentToolCallId"], "call_script6");
    assert_eq!(updates_of(&replayed, "tool_call", "file_write").len(), 1);
    assert_eq!(updates_of(&replayed, "tool_call_update", "file_read").len(), 1);
    assert_eq!(updates_of(&replayed, "tool_call_update", "code_exec").len(), 1);
}

/// A script that declares (or returns) a function ends its turn like any other. A function and the
/// scope it closes over keep each other alive, so whatever a script's `tools.*` holds is never
/// released; if that included the channel the turn waits on, the prompt would never be answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_that_declares_a_function_still_ends_its_turn() {
    for source in [
        "function f() { return 1; } return f();",
        "const g = function () {}; return g;",
        "const h = () => 1; return h;",
        "const o = { get x() { return 5; } }; return o.x;",
    ] {
        let home = TempDir::new().unwrap();
        let mock = one_call_llm("call_fn", "code_exec", &json!({ "source": source })).await;
        write_config(home.path(), &mock.uri(), "");
        let mut c = spawn(home.path(), false);
        c.initialize().await;
        let session = c.new_session(home.path().to_str().unwrap()).await;
        // `prompt_and_collect_updates` returns only once the PromptResponse arrives.
        let updates = c.prompt_and_collect_updates(&session).await;
        assert!(
            !updates_of(&updates, "tool_call_update", "code_exec").is_empty(),
            "{source}: the script ran and its turn ended"
        );
    }
}
