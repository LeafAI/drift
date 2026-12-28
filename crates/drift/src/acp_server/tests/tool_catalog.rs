use super::*;
use crate::config::{ToolsConfig, ToolsMode};

/// A registry tool that needs a path and says which one it ran on.
struct Copier;

impl drift_tools::Tool for Copier {
    fn name(&self) -> &str {
        "file_copy"
    }
    fn description(&self) -> &str {
        "copies a path"
    }
    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(json!({
            "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"]
        }))
        .unwrap()
    }
    fn required_permissions(
        &self,
        input: &Value,
        ctx: &SessionContext,
    ) -> Vec<drift_core::permissions::Permission> {
        drift_tools::fs_read_perm_for_test(input, "path", ctx)
    }
    fn execute(
        &self,
        input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        Ok(json!(format!("copied {}", input["path"].as_str().unwrap_or("?"))))
    }
}

fn mcp_tool(name: &str) -> drift_tools::McpToolInfo {
    drift_tools::McpToolInfo {
        name: name.into(),
        description: Some(format!("does {name}")),
        input_schema: json!({ "type": "object", "properties": {} }),
    }
}

async fn compact_state(
    dir: &std::path::Path,
    allowed: &[&str],
) -> (ServerState, drift_core::Session) {
    let (mut state, session) = make_state_with_persisted_session(dir).await;
    let mut registry = ToolRegistry::new();
    registry.register("file_read", AskFsReadTool);
    registry.register("file_copy", Copier);
    registry.set_permissions(drift_core::permissions::PermissionSet::from_allowed_patterns(
        allowed.iter().copied(),
    ));
    state.tool_registry = Arc::new(registry);
    let mut config = (*state.config).clone();
    config.tools = ToolsConfig { mode: ToolsMode::Compact, always: vec![] };
    state.config = Arc::new(config);
    (state, session)
}

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall { name: name.into(), arguments, id: Some("c1".into()) }
}

async fn offered(state: &ServerState, id: &DriftSessionId) -> Vec<(String, String)> {
    let ctx = AcpServer::make_session_context(state, id).await;
    let list = AcpServer::offered_tools(state, id, ctx).await;
    let tools = list.tools.lock().unwrap();
    tools.iter().map(|t| (t.name.clone(), t.description.clone())).collect()
}

/// Runs a turn in which the model makes `calls`, one reply each, and gives the tool results it saw.
async fn turn(
    state: &mut ServerState,
    id: &DriftSessionId,
    calls: Vec<ToolCall>,
    prompter: Option<Arc<dyn drift_tools::PermissionPrompter>>,
) -> Vec<(String, String)> {
    let mut replies: Vec<GenerateResponse> = calls
        .into_iter()
        .map(|c| GenerateResponse { tool_calls: vec![c], ..Default::default() })
        .collect();
    replies.push(GenerateResponse { text: "done".into(), ..Default::default() });
    state.provider = Arc::new(Mutex::new(MockProvider::new(replies)));
    let before = state.session_manager.get_messages(id).await.unwrap().len();
    state.session_manager.add_message(id, Message::User("go".into())).await.unwrap();
    AcpServer::run_tool_calling_loop(state.clone(), id, None, None, prompter, None).await.unwrap();
    let messages = state.session_manager.get_messages(id).await.unwrap();
    messages[before..]
        .iter()
        .filter_map(|m| match m {
            Message::Tool(t) => Some((t.tool.name.clone(), format!("{:?}", t.output))),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn the_list_is_everything_unless_the_config_says_compact() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = compact_state(dir.path(), &["*"]).await;
    let names = |tools: Vec<(String, String)>| -> Vec<String> {
        tools.into_iter().map(|(name, _)| name).collect()
    };
    let compact = offered(&state, &session.id).await;
    let (_, description) = compact.iter().find(|(n, _)| n == "use_tool").unwrap();
    for hidden in ["file_copy", "delegate", "schedule_wakeup", "code_exec"] {
        assert!(description.contains(hidden), "{hidden} is not named: {description}");
    }
    assert!(!description.contains("file_read"), "{description}");
    assert!(!state.base_system_prompt().contains("code_exec"), "the prompt names a hidden tool");
    let compact = names(compact);
    assert!(compact.contains(&"file_read".into()) && compact.contains(&"plan".into()));
    assert!(!compact.contains(&"file_copy".into()) && !compact.contains(&"delegate".into()));

    let mut config = (*state.config).clone();
    config.tools.always = vec!["delegate".into(), "code_exec".into()];
    state.config = Arc::new(config.clone());
    state.session_manager.set_tool_catalog(&session.id, None);
    assert!(names(offered(&state, &session.id).await).contains(&"delegate".into()));
    assert!(state.base_system_prompt().contains("code_exec"));

    config.tools = ToolsConfig::default();
    state.config = Arc::new(config);
    let ctx = AcpServer::make_session_context(&state, &session.id).await;
    let all = AcpServer::build_llm_tool_list(&state, None, ctx).await;
    let all: Vec<String> = all.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect();
    assert_eq!(names(offered(&state, &session.id).await), all);
    assert!(!all.contains(&"use_tool".into()));
}

#[tokio::test]
async fn a_hidden_tool_is_looked_up_and_then_run() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = compact_state(dir.path(), &["*"]).await;
    let results = turn(
        &mut state,
        &session.id,
        vec![
            call("use_tool", json!({ "name": "file_copy" })),
            call("use_tool", json!({ "name": "file_copy", "arguments": { "path": "/a" } })),
            call("use_tool", json!({ "name": "file_copy", "arguments": "{\"path\": \"/b\"}" })),
            call("file_copy", json!({ "path": "/c" })),
        ],
        None,
    )
    .await;
    assert!(results[0].1.contains("copies a path") && results[0].1.contains("required"));
    for (n, path) in [(1, "/a"), (2, "/b"), (3, "/c")] {
        assert!(results[n].1.contains(&format!("copied {path}")), "{results:?}");
    }
    // The conversation keeps what the model wrote; the record has the tool that ran.
    assert_eq!(results[1].0, "use_tool");
    let trajectory = std::fs::read_dir(dir.path())
        .unwrap()
        .flat_map(|p| walk(&p.unwrap().path()))
        .find(|p| p.ends_with("trajectory.jsonl"))
        .map(|p| std::fs::read_to_string(p).unwrap())
        .unwrap();
    assert_eq!(trajectory.matches("\"tool_name\":\"file_copy\"").count(), 6, "{trajectory}");
}

fn walk(path: &std::path::Path) -> Vec<std::path::PathBuf> {
    if !path.is_dir() {
        return vec![path.to_path_buf()];
    }
    std::fs::read_dir(path).unwrap().flat_map(|e| walk(&e.unwrap().path())).collect()
}

#[tokio::test]
async fn a_wrong_call_runs_nothing_and_gets_the_definition() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = compact_state(dir.path(), &["*"]).await;
    let results = turn(
        &mut state,
        &session.id,
        vec![
            call("use_tool", json!({ "name": "file_copy", "arguments": { "to": "/a" } })),
            call("file_copy", json!({ "to": "/a" })),
            call("use_tool", json!({ "name": "no_such_tool", "arguments": {} })),
            call("use_tool", json!({ "name": "agents" })),
            call("use_tool", json!({})),
        ],
        None,
    )
    .await;
    for (_, result) in &results[..2] {
        assert!(result.contains("needs path") && result.contains("copies a path"), "{result}");
    }
    assert!(!format!("{results:?}").contains("copied"));
    assert!(results[2].1.contains("no tool or group named no_such_tool"));
    assert!(results[3].1.contains("delegation_check") && !results[3].1.contains("file_copy"));
    assert!(results[4].1.contains("schedule_wakeup"));
}

#[tokio::test]
async fn approval_is_asked_for_the_tool_itself() {
    let dir = tempfile::tempdir().unwrap();
    for (decision, copied) in [
        (drift_tools::PromptDecision::AllowOnce, true),
        (drift_tools::PromptDecision::RejectOnce(None), false),
    ] {
        let (mut state, session) = compact_state(&dir.path().join(copied.to_string()), &[]).await;
        state.permissions.mode = PermissionMode::Ask;
        let asks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompter = Arc::new(ScriptedPrompter { decision, asks: asks.clone() });
        let results = turn(
            &mut state,
            &session.id,
            vec![call("use_tool", json!({ "name": "file_copy", "arguments": { "path": "/a" } }))],
            Some(prompter),
        )
        .await;
        assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(results[0].1.contains("copied /a"), copied, "{results:?}");
    }
}

#[tokio::test]
async fn a_tool_the_policy_forbids_is_not_named_and_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = compact_state(dir.path(), &["*"]).await;
    with_policy(&mut state, "disabled_tools: [file_copy]\n");
    let tools = offered(&state, &session.id).await;
    assert!(!tools.iter().any(|(_, description)| description.contains("file_copy")));
    for arguments in [json!({ "path": "/a" }), json!({}), Value::Null] {
        let results = turn(
            &mut state,
            &session.id,
            vec![call("use_tool", json!({ "name": "file_copy", "arguments": arguments }))],
            None,
        )
        .await;
        assert!(results[0].1.contains("disabled by the policy"), "{results:?}");
    }

    with_policy(&mut state, "disabled_tools: [use_tool]\n");
    let names: Vec<String> =
        offered(&state, &session.id).await.into_iter().map(|(n, _)| n).collect();
    assert!(names.contains(&"file_copy".into()) && !names.contains(&"use_tool".into()));
}

#[tokio::test]
async fn a_server_that_connects_later_is_announced_and_leaves_the_list_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = compact_state(dir.path(), &["*"]).await;
    let big: Vec<_> = (0..11).map(|n| mcp_tool(&format!("big__t{n}"))).collect();
    let mut servers = big.clone();
    servers.push(mcp_tool("small__one"));
    state.mcp_client_manager = Arc::new(RecordingMcpClient::new(servers.clone()));
    let before = offered(&state, &session.id).await;
    assert!(before.iter().any(|(n, _)| n == "small__one"));
    assert!(!before.iter().any(|(n, _)| n.starts_with("big__")));
    assert!(before.iter().any(|(n, d)| n == "use_tool" && d.contains("- big: big__t0")));

    servers.push(mcp_tool("late__one"));
    state.mcp_client_manager = Arc::new(RecordingMcpClient::new(servers));
    assert_eq!(offered(&state, &session.id).await, before, "the list changed");
    let results = turn(
        &mut state,
        &session.id,
        vec![
            call("file_read", json!({ "path": "/a" })),
            call("use_tool", json!({ "name": "late__one", "arguments": {} })),
        ],
        None,
    )
    .await;
    assert!(results[0].1.contains("late__one"), "not announced: {results:?}");
    assert!(!results[1].1.contains("New tools"), "announced twice: {results:?}");
    assert!(!results[1].1.contains("error"), "{results:?}");
}

#[test]
fn a_replayed_call_is_shown_as_the_tool_it_ran() {
    let ran = json!({ "name": "file_copy", "arguments": { "path": "/a" } });
    let SessionUpdate::ToolCall(shown) = AcpServer::replay_tool_call_update("use_tool", "c1", ran)
    else {
        panic!("a tool call")
    };
    assert_eq!(shown.title, "file_copy");
    assert_eq!(shown.raw_input, Some(json!({ "path": "/a" })));
}
