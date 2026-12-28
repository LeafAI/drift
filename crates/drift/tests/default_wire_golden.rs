//! The default build must keep speaking the protocol it always did.
//!
//! This replays four scripted conversations against a real `drift acp` over
//! stdio -- plain chat, file tools in `bypass`, permission prompts in `ask`, and
//! a denial in `enforce` -- and compares every frame the server sends (including
//! a `session/list` and a `session/load` replay) with `golden/default_wire.json`.
//!
//! The golden file was recorded from the last release before the web transport
//! work (commit 048aae3), not from the current code, so a pass means "unchanged
//! since then" rather than "unchanged since I last looked". The only normalised
//! differences are things that cannot be stable (session ids, the temp home, the
//! request ids the server picks) plus `_meta.approvalId`, the one field added
//! since (additive, and ignorable by any client).
//!
//! One deliberate edit since the recording: `initialize`'s `_meta.tools` now also lists the eight
//! tools the turn loop intercepts (`ask_user`, `code_exec`, `compact`, `delegate`,
//! `delegation_check`, `plan`, `schedule_wakeup`, `session_info_update`), because it is meant to
//! name the tools the model is offered and those were missing. Only that list changed, in each of
//! the four scenarios, and only by additions; every other frame is byte-for-byte the recorded one.
//!
//! A second deliberate edit: `available_commands_update` lists the `/input` command, right after
//! `/task`. Again only an addition, in every scenario that sends the list; no frame changed
//! otherwise.
//!
//! A third deliberate edit records the peer attachment capability, four agent tools,
//! /peer command, and additive sharing/runtime fields in session/list. All existing
//! conversation, tool and permission frames remain subject to exact comparison.
//!
//! A fourth deliberate edit records the queue capability, local messaging tools,
//! queueLength, and the new abort/prompt/queue commands. The /cancel and /input
//! descriptions reflect non-preemptive execution; other frames remain exact.
//!
//! The peer tool split replaces the advertised agent_talk name with agent_prompt
//! and agent_session; all other wire fields and frames remain exact.
//!
//! Queue promotion adds two capability fields; progress notifications are opt-in.
//!
//! History paging adds one capability entry, `cc.leafai/sessionHistory`, to `initialize` in each
//! scenario; going on after a lost connection adds three opt-in keys to it. Nothing else changed: a `session/load` that asks for no limit (as every scenario
//! here does) replays the whole history, frame for frame as recorded.
//!
//! To re-record from a baseline binary:
//! `DRIFT_GOLDEN_RECORD=1 DRIFT_GOLDEN_BIN=/path/to/old/drift cargo test -p drift --test default_wire_golden`

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::timeout;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const READ_TIMEOUT: Duration = Duration::from_secs(30);
const QUIET: Duration = Duration::from_millis(900);

struct Script {
    calls: Vec<(&'static str, Value)>,
}

impl wiremock::Respond for Script {
    fn respond(&self, request: &wiremock::Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
        let done = body["messages"]
            .as_array()
            .map(|m| m.iter().filter(|x| x["role"] == "tool").count())
            .unwrap_or(0);
        let usage = json!({"prompt_tokens":1,"completion_tokens":1,"total_tokens":2});
        match self.calls.get(done) {
            Some((tool, args)) => ResponseTemplate::new(200).set_body_json(json!({
                "id":"c","object":"chat.completion","created":0,"model":"m",
                "choices":[{"index":0,"finish_reason":"tool_calls","message":{"role":"assistant",
                    "content":null,"tool_calls":[{"id":format!("call_{done}"),"type":"function",
                    "function":{"name":tool,"arguments":args.to_string()}}]}}],
                "usage":usage})),
            None => ResponseTemplate::new(200).set_body_json(json!({
                "id":"c","object":"chat.completion","created":0,"model":"m",
                "choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant",
                    "content":"all done","tool_calls":null,"tool_call_id":null}}],
                "usage":usage})),
        }
    }
}

struct Run {
    frames: Vec<Value>,
    session_id: String,
    home: String,
}

fn binary() -> PathBuf {
    if std::env::var_os("DRIFT_GOLDEN_RECORD").is_some()
        && let Some(p) = std::env::var_os("DRIFT_GOLDEN_BIN")
    {
        return p.into();
    }
    env!("CARGO_BIN_EXE_drift").into()
}

async fn play(mode: &str, calls: Vec<(&'static str, Value)>) -> Run {
    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(Script { calls })
        .mount(&mock)
        .await;
    // Resolved, as drift reports it: the temporary directory of macOS is a symlink.
    let home = TempDir::new_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
    let project = home.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(home.path().join(".drift")).unwrap();
    std::fs::write(
        home.path().join(".drift/config.yaml"),
        format!(
            "default_provider: mock\nproviders:\n  mock:\n    type: openai-compatible\n    model: m\n    \
             api_key: k\n    base_url: {}\npermissions:\n  mode: {mode}\n  allow: []\n  deny: []\n",
            mock.uri()
        ),
    )
    .unwrap();

    let mut child: Child = Command::new(binary())
        .args(["--log-level", "error", "acp", "--loop", "__e2e_none__"])
        .current_dir(&project)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn drift");
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    let mut frames = Vec::new();
    let project_str = project.to_str().unwrap().to_string();

    send(&mut stdin, 1, "initialize", json!({"protocolVersion":1,"clientCapabilities":{}})).await;
    read_until(&mut out, &mut frames, &mut stdin, |v| v["id"] == json!(1)).await;
    send(&mut stdin, 2, "session/new", json!({"cwd":project_str,"mcpServers":[]})).await;
    let new = read_until(&mut out, &mut frames, &mut stdin, |v| v["id"] == json!(2)).await;
    let session_id = new["result"]["sessionId"].as_str().unwrap().to_string();
    send(
        &mut stdin,
        3,
        "session/prompt",
        json!({"sessionId":session_id,"prompt":[{"type":"text","text":"go"}]}),
    )
    .await;
    read_until(&mut out, &mut frames, &mut stdin, |v| v["id"] == json!(3)).await;
    drain(&mut out, &mut frames, &mut stdin).await;
    send(&mut stdin, 4, "session/list", json!({})).await;
    read_until(&mut out, &mut frames, &mut stdin, |v| v["id"] == json!(4)).await;
    send(
        &mut stdin,
        5,
        "session/load",
        json!({"sessionId":session_id,"cwd":project_str,"mcpServers":[]}),
    )
    .await;
    read_until(&mut out, &mut frames, &mut stdin, |v| v["id"] == json!(5)).await;
    drain(&mut out, &mut frames, &mut stdin).await;
    drop(stdin);
    Run { frames, session_id, home: home.path().to_str().unwrap().to_string() }
}

async fn send(stdin: &mut ChildStdin, id: i64, method: &str, params: Value) {
    let mut line = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}).to_string();
    line.push('\n');
    stdin.write_all(line.as_bytes()).await.unwrap();
    stdin.flush().await.unwrap();
}

/// Answers a permission request the way a user clicking "Allow once" would.
async fn auto_allow(stdin: &mut ChildStdin, v: &Value) {
    if v["method"] == "session/request_permission" {
        let mut line = json!({"jsonrpc":"2.0","id":v["id"],
            "result":{"outcome":{"outcome":"selected","optionId":"allow-once"}}})
        .to_string();
        line.push('\n');
        stdin.write_all(line.as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
    }
}

async fn read_until(
    out: &mut BufReader<ChildStdout>,
    frames: &mut Vec<Value>,
    stdin: &mut ChildStdin,
    pred: impl Fn(&Value) -> bool,
) -> Value {
    timeout(READ_TIMEOUT, async {
        loop {
            let mut line = String::new();
            if out.read_line(&mut line).await.unwrap() == 0 {
                panic!("drift closed stdout; frames: {frames:#?}");
            }
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else { continue };
            frames.push(v.clone());
            auto_allow(stdin, &v).await;
            if pred(&v) {
                return v;
            }
        }
    })
    .await
    .expect("timed out waiting for a frame")
}

/// Reads whatever else arrives until the server has been quiet for a while.
async fn drain(out: &mut BufReader<ChildStdout>, frames: &mut Vec<Value>, stdin: &mut ChildStdin) {
    loop {
        let mut line = String::new();
        match timeout(QUIET, out.read_line(&mut line)).await {
            Ok(Ok(n)) if n > 0 => {
                if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                    frames.push(v.clone());
                    auto_allow(stdin, &v).await;
                }
            }
            _ => return,
        }
    }
}

/// `2026-10-08T11:06:11.619128416+00:00` and friends: a clock reading, never stable.
fn is_timestamp(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 20
        && b[4] == b'-'
        && b[7] == b'-'
        && b[10] == b'T'
        && b[13] == b':'
        && b[16] == b':'
        && b[..4].iter().all(u8::is_ascii_digit)
        && (s.ends_with('Z') || s.contains('+') || s[19..].contains('-'))
}

/// Removes everything that is legitimately different between two runs.
fn normalise(run: &Run) -> Value {
    fn walk(v: &Value, sid: &str, home: &str) -> Value {
        match v {
            Value::String(s) => {
                let s = s.replace(sid, "<SID>").replace(home, "<HOME>");
                Value::String(if is_timestamp(&s) { "<TIMESTAMP>".to_string() } else { s })
            }
            Value::Array(a) => Value::Array(a.iter().map(|x| walk(x, sid, home)).collect()),
            Value::Object(o) => {
                let mut m = Map::new();
                for (k, x) in o {
                    m.insert(k.clone(), walk(x, sid, home));
                }
                Value::Object(m)
            }
            other => other.clone(),
        }
    }
    let frames = run.frames.iter().map(|f| {
        let mut f = walk(f, &run.session_id, &run.home);
        if f["method"] == "session/request_permission" {
            if let Some(o) = f.as_object_mut() {
                o.remove("id"); // chosen by the server, a fresh UUID each time
            }
            if let Some(meta) = f["params"]["_meta"].as_object_mut() {
                meta.remove("approvalId"); // additive field, see the module docs
            }
            // Earlier releases sent `"_meta": null` here; a null or empty `_meta` is
            // the same as none to any client, so none of them is distinguished.
            let empty = match &f["params"]["_meta"] {
                Value::Null => true,
                Value::Object(m) => m.is_empty(),
                _ => false,
            };
            if empty && let Some(p) = f["params"].as_object_mut() {
                p.remove("_meta");
            }
        }
        f
    });
    Value::Array(frames.collect())
}

/// (name, permission mode, the tool calls the mock model makes in order)
type Scenario = (&'static str, &'static str, Vec<(&'static str, Value)>);

fn scenarios() -> Vec<Scenario> {
    vec![
        ("plain-chat", "bypass", vec![]),
        (
            "file-tools-in-bypass",
            "bypass",
            vec![
                ("file_write", json!({"path":"a.txt","content":"one\ntwo\n"})),
                ("file_edit", json!({"path":"a.txt","old_string":"two","new_string":"TWO"})),
                ("file_append", json!({"path":"a.txt","content":"three\n"})),
                ("shell_exec", json!({"command":"echo hi"})),
            ],
        ),
        (
            "permission-prompts-in-ask",
            "ask",
            vec![
                ("shell_exec", json!({"command":"echo hi"})),
                ("file_write", json!({"path":"b.txt","content":"x"})),
            ],
        ),
        (
            "denial-in-enforce",
            "enforce",
            vec![("file_write", json!({"path":"c.txt","content":"x"}))],
        ),
    ]
}

fn golden_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden/default_wire.json")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_default_build_still_speaks_the_protocol_recorded_before_the_web_work() {
    let mut actual = Map::new();
    for (name, mode, calls) in scenarios() {
        actual.insert(name.to_string(), normalise(&play(mode, calls).await));
    }
    let actual = Value::Object(actual);

    if std::env::var_os("DRIFT_GOLDEN_RECORD").is_some() {
        std::fs::write(golden_path(), serde_json::to_string_pretty(&actual).unwrap() + "\n")
            .unwrap();
        eprintln!("recorded {}", golden_path().display());
        return;
    }

    let golden: Value = serde_json::from_str(
        &std::fs::read_to_string(golden_path()).expect("golden/default_wire.json is missing"),
    )
    .unwrap();
    for (name, _, _) in scenarios() {
        let (want, got) = (&golden[name], &actual[name]);
        if want != got {
            let (w, g) = (want.as_array().unwrap(), got.as_array().unwrap());
            let first = w.iter().zip(g).position(|(a, b)| a != b);
            panic!(
                "scenario {name}: the wire changed.\n  frames: golden {} vs now {}\n  first differing \
                 frame index: {first:?}\n  golden: {}\n  now:    {}",
                w.len(),
                g.len(),
                first.map(|i| w[i].to_string()).unwrap_or_default(),
                first.map(|i| g[i].to_string()).unwrap_or_default(),
            );
        }
    }
}
