//! One end-to-end regression for how drift spends a ChatGPT subscription.
//!
//! It runs the real tool loop and the real ChatGPT client against a fake backend and asserts the
//! properties of the wire traffic that decide how much quota a task costs: how many requests it
//! makes, whether each one can reuse the previous one's cached prefix, whether the model is made
//! to reason again for work it already did, and whether a runaway loop is stopped.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use aisdk::core::Message;
use drift_core::{SessionContext, SessionId, SessionManager};
use drift_provider::{DriftProvider, DriftProviderConfig, TextGenerator};
use drift_tools::{Tool, ToolRegistry};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use crate::acp_server::{AcpServer, ServerState, tests_support};

/// A 1x1 PNG, so the image path goes through the real decode-and-cap validation.
const PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC";
const MODEL: &str = "gpt-quota-test";

struct Snap;
impl Tool for Snap {
    fn name(&self) -> &str {
        "snap"
    }
    fn description(&self) -> &str {
        "returns a screenshot"
    }
    fn execute(
        &self,
        _input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Ok(json!({"note": "shot", "media": [{"data": PNG_B64, "mime_type": "image/png"}]}))
    }
}

struct Echo;
impl Tool for Echo {
    fn name(&self) -> &str {
        "alpha_echo"
    }
    fn description(&self) -> &str {
        "echoes"
    }
    fn execute(
        &self,
        input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
        Ok(input.clone())
    }
}

enum Step {
    Sse(String),
    Status(u16, &'static str),
}

#[derive(Clone)]
struct Seen {
    body: Value,
    session_header: String,
}

/// The requests recorded so far, copied out so no lock is held while the test awaits.
fn recorded(seen: &Mutex<Vec<Seen>>) -> Vec<Seen> {
    seen.lock().unwrap().clone()
}

fn event(name: &str, data: Value) -> String {
    format!("event: {name}\ndata: {data}\n\n")
}

fn reasoning_done(id: &str, enc: &str) -> String {
    event(
        "response.output_item.done",
        json!({"item": {"type": "reasoning", "id": id, "summary": [], "encrypted_content": enc}}),
    )
}

fn call_done(call_id: &str, name: &str, args: &str) -> String {
    event(
        "response.output_item.done",
        json!({"item": {"type": "function_call", "call_id": call_id, "name": name, "arguments": args}}),
    )
}

fn completed(input: u64, cached: u64, output: u64) -> String {
    event(
        "response.completed",
        json!({"response": {"usage": {
            "input_tokens": input, "input_tokens_details": {"cached_tokens": cached},
            "output_tokens": output, "output_tokens_details": {"reasoning_tokens": output / 2},
        }}}),
    )
}

fn text_done(text: &str) -> String {
    event("response.output_text.delta", json!({"delta": text})) + &completed(10, 0, 2)
}

async fn backend(script: Vec<Step>) -> (MockServer, Arc<Mutex<Vec<Seen>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let script =
        Arc::new(Mutex::new(script.into_iter().collect::<std::collections::VecDeque<_>>()));
    let server = MockServer::start().await;
    let recorded = seen.clone();
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(move |req: &Request| {
            recorded.lock().unwrap().push(Seen {
                body: serde_json::from_slice(&req.body).expect("request body is JSON"),
                session_header: req
                    .headers
                    .get("session_id")
                    .map(|v| v.to_str().unwrap_or_default().to_string())
                    .unwrap_or_default(),
            });
            match script
                .lock()
                .unwrap()
                .pop_front()
                .expect("the backend was called more often than scripted")
            {
                Step::Sse(body) => {
                    ResponseTemplate::new(200).set_body_raw(body, "text/event-stream")
                }
                Step::Status(code, body) => ResponseTemplate::new(code).set_body_string(body),
            }
        })
        .mount(&server)
        .await;
    (server, seen)
}

fn auth_file(dir: &std::path::Path) -> std::path::PathBuf {
    let jwt = "eyJhbGciOiJub25lIn0.eyJleHAiOiA0MTAyNDQ0ODAwfQ.";
    let file = dir.join("auth.json");
    std::fs::write(
        &file,
        json!({"access_token": jwt, "refresh_token": "r", "id_token": "i",
               "account_id": "acct", "last_refresh": "2026-01-01T00:00:00Z"})
        .to_string(),
    )
    .unwrap();
    file
}

/// A server as a fresh process would build it: new client, new session manager.
fn server_state(
    uri: &str,
    auth: &std::path::Path,
    sessions: &std::path::Path,
    budget: Option<u32>,
) -> ServerState {
    let config = DriftProviderConfig::new("openai-chatgpt", MODEL)
        .with_base_url(uri)
        .with_chatgpt_auth_path(auth.to_string_lossy())
        .with_reasoning_effort("low");
    let provider = DriftProvider::new(config).expect("provider");
    let mut registry = ToolRegistry::new();
    registry.register("snap", Snap);
    registry.register("alpha_echo", Echo);
    let manager = SessionManager::with_persistence(sessions.to_path_buf(), "quota".to_string());
    ServerState {
        provider: Arc::new(tokio::sync::Mutex::new(provider))
            as Arc<tokio::sync::Mutex<dyn TextGenerator>>,
        tool_registry: Arc::new(registry),
        acp_binding: drift_script_ai::AcpBinding::new(manager.clone()),
        session_manager: manager,
        max_generations_per_turn: budget,
        ..tests_support::state()
    }
}

async fn run_turn(state: &ServerState, sid: &SessionId, prompt: &str) -> String {
    state.session_manager.add_message(sid, Message::User(prompt.into())).await.unwrap();
    AcpServer::run_tool_calling_loop(state.clone(), sid, None, None, None, None)
        .await
        .unwrap_or_else(|e| panic!("turn {prompt:?} should complete: {e:?}"))
}

fn input(seen: &Seen) -> Vec<Value> {
    seen.body["input"].as_array().expect("input array").clone()
}

fn reasoning_items(input: &[Value]) -> Vec<&Value> {
    input.iter().filter(|i| i["type"] == "reasoning").collect()
}

fn tool_names(seen: &Seen) -> Vec<String> {
    seen.body["tools"]
        .as_array()
        .map(|t| t.iter().map(|t| t["name"].as_str().unwrap().to_string()).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn thinking_effort_is_session_local_and_survives_restore() {
    let dir = tempfile::tempdir().unwrap();
    let auth = auth_file(dir.path());
    let (backend, seen) = backend(vec![
        Step::Sse(text_done("one")),
        Step::Sse(text_done("two")),
        Step::Sse(text_done("three")),
        Step::Sse(text_done("four")),
    ])
    .await;
    let sessions = dir.path().join("sessions");
    let state = server_state(&backend.uri(), &auth, &sessions, None);
    let a = state.session_manager.create_session("high".into()).await.id;
    let b = state.session_manager.create_session("default".into()).await.id;
    state.session_manager.set_session_config_option(&a, "reasoning_effort", "high").await.unwrap();
    assert_eq!(run_turn(&state, &a, "one").await, "one");
    assert_eq!(run_turn(&state, &b, "two").await, "two");
    drop(state);
    let restored = server_state(&backend.uri(), &auth, &sessions, None);
    restored.session_manager.restore_session(&a).await.unwrap();
    assert_eq!(run_turn(&restored, &a, "three").await, "three");
    restored
        .session_manager
        .set_session_config_option(&a, "reasoning_effort", "default")
        .await
        .unwrap();
    assert_eq!(run_turn(&restored, &a, "four").await, "four");
    let levels: Vec<_> = recorded(&seen)
        .iter()
        .map(|call| call.body["reasoning"]["effort"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(levels, vec!["high", "low", "high", "low"]);
}

#[tokio::test]
async fn a_tool_using_task_spends_the_minimum_quota() {
    let dir = tempfile::tempdir().unwrap();
    let auth = auth_file(dir.path());
    let (server, seen) = backend(vec![
        // The task: look at the screen, call a tool, answer.
        Step::Sse(
            reasoning_done("rs_1", "enc-1")
                + &call_done("call_1", "snap", "{}")
                + &completed(1000, 0, 80),
        ),
        Step::Sse(
            reasoning_done("rs_2", "enc-2")
                + &call_done("call_2", "alpha_echo", "{\"n\":1}")
                + &completed(1200, 1000, 60),
        ),
        Step::Sse(text_done("done")),
        // After a restart: one more question.
        Step::Sse(text_done("again")),
        // The backend refuses the replayed reasoning once; the call must still succeed.
        Step::Status(400, r#"{"error":{"message":"invalid encrypted content"}}"#),
        Step::Sse(text_done("recovered")),
    ])
    .await;
    let sessions = dir.path().join("sessions");

    // ---- Turn 1: three model calls, nothing wasted -------------------------------------------
    let state = server_state(&server.uri(), &auth, &sessions, None);
    let sid = state.session_manager.create_session("quota".into()).await.id;
    assert_eq!(run_turn(&state, &sid, "inspect the screen").await, "done");

    let calls = recorded(&seen);
    assert_eq!(calls.len(), 3, "one model call per step, no duplicate or retried generation");

    // Cache: every request names the same conversation, and each request is the previous one plus
    // new items at the end, so the backend can reuse everything it already processed.
    let key = calls[0].body["prompt_cache_key"].as_str().expect("a cache key is sent").to_string();
    for c in calls.iter() {
        assert_eq!(c.body["prompt_cache_key"], key.as_str());
        assert_eq!(c.session_header, key, "the session header follows the same key");
        assert_eq!(c.body["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(
            c.body["reasoning"],
            json!({"effort": "low"}),
            "the economy setting is honoured"
        );
        assert_eq!(c.body["store"], false);
    }
    for pair in calls.windows(2) {
        let (earlier, later) = (input(&pair[0]), input(&pair[1]));
        assert_eq!(
            later[..earlier.len()],
            earlier[..],
            "a later request must extend the earlier one byte for byte"
        );
    }
    let names = tool_names(&calls[0]);
    assert!(names.windows(2).all(|w| w[0] <= w[1]), "tools are sent in a stable order: {names:?}");
    assert!(calls.iter().all(|c| tool_names(c) == names), "the tool list never changes mid-task");

    // Reasoning: what the model worked out is sent back, not paid for again.
    let second = input(&calls[1]);
    assert_eq!(reasoning_items(&second).len(), 1);
    let third = input(&calls[2]);
    let enc: Vec<&str> =
        reasoning_items(&third).iter().map(|r| r["encrypted_content"].as_str().unwrap()).collect();
    assert_eq!(enc, ["enc-1", "enc-2"]);
    let pos = |items: &[Value], kind: &str, call: &str| {
        items.iter().position(|i| i["type"] == kind && i["call_id"] == call)
    };
    let reasoning_at = third.iter().position(|i| i["encrypted_content"] == "enc-1").unwrap();
    assert_eq!(
        Some(reasoning_at + 1),
        pos(&third, "function_call", "call_1"),
        "reasoning directly precedes its call"
    );
    assert!(
        reasoning_items(&third).iter().all(|r| r.get("id").is_none()),
        "store:false leaves no server id to point at"
    );

    // Images: what the tool saw reaches the model, so it does not ask to look again.
    let shot = &third[pos(&third, "function_call_output", "call_1").unwrap()]["output"];
    assert_eq!(shot[1]["type"], "input_image");
    assert!(shot[1]["image_url"].as_str().unwrap().starts_with("data:image/png;base64,"));

    // ---- After a restart: the stored reasoning is still there -------------------------------
    let restarted = server_state(&server.uri(), &auth, &sessions, None);
    restarted.session_manager.restore_session(&sid).await.expect("session restored from disk");
    assert_eq!(run_turn(&restarted, &sid, "and once more").await, "again");
    let calls = recorded(&seen);
    assert_eq!(calls.len(), 4);
    let resumed = input(&calls[3]);
    let enc: Vec<&str> = reasoning_items(&resumed)
        .iter()
        .map(|r| r["encrypted_content"].as_str().unwrap())
        .collect();
    assert_eq!(enc, ["enc-1", "enc-2"], "reasoning survived a save and reload");
    assert_eq!(
        calls[3].body["prompt_cache_key"],
        key.as_str(),
        "a new process joins the same cached conversation"
    );
    assert_eq!(calls[3].session_header, key);

    // ---- A refused replay costs one cheap call, not the turn --------------------------------
    assert_eq!(run_turn(&restarted, &sid, "last one").await, "recovered");
    let calls = recorded(&seen);
    assert_eq!(calls.len(), 6, "the rejected call plus exactly one retry");
    assert_eq!(reasoning_items(&input(&calls[4])).len(), 2);
    assert!(
        reasoning_items(&input(&calls[5])).is_empty(),
        "the retry leaves the rejected items out"
    );
    assert_eq!(input(&calls[5]).len(), input(&calls[4]).len() - 2, "and changes nothing else");
}

#[tokio::test]
async fn a_runaway_loop_is_stopped_before_it_burns_the_quota() {
    let dir = tempfile::tempdir().unwrap();
    let auth = auth_file(dir.path());
    // The model keeps asking for a tool forever; the backend would serve this indefinitely.
    let script = (0..5)
        .map(|n| Step::Sse(call_done(&format!("c{n}"), "alpha_echo", "{}") + &completed(100, 0, 5)))
        .collect();
    let (server, seen) = backend(script).await;
    let state = server_state(&server.uri(), &auth, &dir.path().join("sessions"), Some(3));
    let sid = state.session_manager.create_session("loop".into()).await.id;

    let reply = tokio::time::timeout(Duration::from_secs(30), run_turn(&state, &sid, "go"))
        .await
        .expect("the turn ends on its own");
    assert_eq!(recorded(&seen).len(), 3, "no fourth model call is made");
    assert!(reply.contains("Paused after 3 model calls"), "{reply}");
    assert!(reply.contains("continue"), "the user is told how to go on: {reply}");
}

/// The same six-step task, done both ways against the fake backend: one model call per step, and
/// one `code_exec` script. The point of `code_exec` is the second number, so it is measured on the
/// wire: model calls made, and how much of the conversation each of them had to resend.
#[tokio::test]
async fn code_exec_does_a_multi_step_task_in_one_model_call_instead_of_one_per_step() {
    let dir = tempfile::tempdir().unwrap();
    let auth = auth_file(dir.path());
    const STEPS: usize = 6;

    // Way 1: the model asks for one tool per step, then answers.
    let mut step_by_step = (0..STEPS)
        .map(|n| {
            Step::Sse(
                call_done(&format!("c{n}"), "alpha_echo", &format!("{{\"n\":{n}}}"))
                    + &completed(1000, 900, 20),
            )
        })
        .collect::<Vec<_>>();
    step_by_step.push(Step::Sse(text_done("all six done")));
    let (server, seen) = backend(step_by_step).await;
    let state = server_state(&server.uri(), &auth, &dir.path().join("a"), None);
    let sid = state.session_manager.create_session("a".into()).await.id;
    assert_eq!(run_turn(&state, &sid, "do the six steps").await, "all six done");
    let step_calls = recorded(&seen);

    // Way 2: the model writes one script that does the same six steps and prints a summary.
    let script = r#"
        const seen = [];
        for (let n = 0; n < 6; n++) {
          const r = await tools.alpha_echo({ n: n });
          seen.push(r.n);
        }
        text("steps: " + seen.join(","));
        return seen.length;
    "#;
    let (server, seen) = backend(vec![
        Step::Sse(
            call_done("s1", "code_exec", &json!({ "source": script }).to_string())
                + &completed(1000, 900, 60),
        ),
        Step::Sse(text_done("all six done")),
    ])
    .await;
    let state = server_state(&server.uri(), &auth, &dir.path().join("b"), None);
    let sid = state.session_manager.create_session("b".into()).await.id;
    assert_eq!(run_turn(&state, &sid, "do the six steps").await, "all six done");
    let script_calls = recorded(&seen);

    assert_eq!(step_calls.len(), STEPS + 1, "one model call per step, plus the answer");
    assert_eq!(script_calls.len(), 2, "one call to write the script, one to answer");

    // What the model is sent after the script ran: the six results are NOT in the conversation, only
    // the printed summary and the return value, so the follow-up request is small.
    let after = input(&script_calls[1]);
    let output = after
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .expect("the script's result was sent back");
    let sent = output["output"].to_string();
    assert!(sent.contains("steps: 0,1,2,3,4,5"), "{sent}");
    assert!(sent.contains("\"tool_calls\":6") || sent.contains("tool_calls\\\":6"), "{sent}");

    // The conversation the final answer was produced from is shorter with the script.
    let step_final = input(step_calls.last().unwrap()).len();
    let script_final = after.len();
    assert!(
        script_final < step_final,
        "the script's final request has {script_final} items, step-by-step has {step_final}"
    );
    // And the tool is offered to the model by default.
    assert!(
        tool_names(&script_calls[0]).contains(&"code_exec".to_string()),
        "{:?}",
        tool_names(&script_calls[0])
    );
}
