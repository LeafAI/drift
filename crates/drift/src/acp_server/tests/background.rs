use super::*;

// ========================================================================
// background exec tests (shell_exec / script_exec / code_exec with background: true)
// ========================================================================

/// A state whose session persists to `dir`, whose model's next answer is `followup`, and whose
/// registry has the real shell and script tools.
async fn background_state(
    dir: &std::path::Path,
    followup: &str,
) -> (ServerState, drift_core::Session) {
    let (mut state, session) = make_state_with_persisted_session(dir).await;
    state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
        text: followup.to_string(),
        is_finished: true,
        ..Default::default()
    }]))) as Arc<Mutex<dyn TextGenerator>>;
    let mut registry = ToolRegistry::new();
    registry.register("shell_exec", drift_tools::ShellExecTool);
    registry.register("script_exec", drift_tools::ScriptExecTool);
    state.tool_registry = Arc::new(registry);
    (state, session)
}

fn bg_call(tool: &str, args: serde_json::Value) -> drift_provider::ToolCall {
    let mut args = args;
    args["background"] = serde_json::json!(true);
    drift_provider::ToolCall {
        id: Some(format!("call-{tool}")),
        name: tool.to_string(),
        arguments: args,
    }
}

async fn wait_for_report(
    state: &ServerState,
    session: &drift_core::Session,
    needle: &str,
) -> String {
    // Long, because a loaded machine can take seconds to start the 50 processes of one script.
    for _ in 0..2400 {
        for m in state.session_manager.get_messages(&session.id).await.unwrap() {
            if let Message::User(u) = &m {
                let text = u.content.to_string();
                if text.contains("[background task") && text.contains(needle) {
                    return text;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("no background report containing {needle:?} arrived");
}

#[tokio::test]
async fn a_background_shell_exec_returns_at_once_with_a_task_id_and_does_not_wait() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "seen").await;
    let began = std::time::Instant::now();
    let result =
        start(&state, &session, &bg_call("shell_exec", serde_json::json!({"command": "sleep 3"})))
            .await;
    assert!(began.elapsed() < Duration::from_secs(1), "it must not wait for the command");
    assert!(!result.is_error, "{:?}", result.content);
    assert_eq!(result.content["status"], "started");
    assert_eq!(result.content["task_id"], "task-1");
    let tasks = state.session_manager.list_background_tasks(&session.id).await;
    assert_eq!(tasks.len(), 1);
    assert_eq!(tasks[0].kind, "shell_exec");
    assert!(tasks[0].description.contains("sleep 3"), "{}", tasks[0].description);
    state.session_manager.cancel_background_task(&session.id, "task-1").await.unwrap();
}

#[tokio::test]
async fn a_finished_background_command_reports_its_exit_code_and_output_and_the_model_continues() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "I saw the build finish").await;
    start(
        &state,
        &session,
        &bg_call(
            "shell_exec",
            serde_json::json!({"command": "echo building; echo oops 1>&2; exit 3"}),
        ),
    )
    .await;
    let report = wait_for_report(&state, &session, "exited with code 3").await;
    assert!(report.contains("shell_exec [task-1]"), "{report}");
    assert!(report.contains("building"), "stdout is in the report: {report}");
    assert!(report.contains("oops"), "stderr is in the report: {report}");
    // and the model is given a turn to react to it
    let mut continued = false;
    for _ in 0..200 {
        let msgs = state.session_manager.get_messages(&session.id).await.unwrap();
        continued = msgs.iter().any(|m| matches!(m, Message::Assistant(a) if matches!(&a.content, LanguageModelResponseContentType::Text(t) if t == "I saw the build finish")));
        if continued {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(continued, "a follow-up turn runs after the report is added");
    let tasks = state.session_manager.list_background_tasks(&session.id).await;
    assert_eq!(tasks[0].status, drift_core::BackgroundTaskStatus::Completed);
}

#[tokio::test]
async fn a_background_script_exec_runs_and_reports() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    start(
        &state,
        &session,
        &bg_call("script_exec", serde_json::json!({"source": "let a = 1 + 1;"})),
    )
    .await;
    let report = wait_for_report(&state, &session, "script_exec [task-1]").await;
    assert!(report.contains("finished"), "{report}");
}

#[tokio::test]
async fn a_background_script_that_fails_reports_the_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    start(
        &state,
        &session,
        &bg_call("script_exec", serde_json::json!({"source": "this is not ( valid"})),
    )
    .await;
    let report = wait_for_report(&state, &session, "failed").await;
    assert!(report.contains("script_exec [task-1]"), "{report}");
    let tasks = state.session_manager.list_background_tasks(&session.id).await;
    assert_eq!(tasks[0].status, drift_core::BackgroundTaskStatus::Failed);
}

#[test]
fn a_background_run_with_no_timeout_secs_gets_the_default_not_a_short_one() {
    let default = Duration::from_secs(drift_tools::MAX_SECONDS);
    for args in [
        serde_json::json!({"command": "x"}),
        serde_json::json!({"command": "x", "timeout_secs": 0}),
        serde_json::json!({"command": "x", "timeout_secs": "9"}),
        serde_json::json!({"command": "x", "timeout_secs": null}),
    ] {
        assert_eq!(background_timeout(&args), default, "{args}");
    }
    assert_eq!(background_timeout(&serde_json::json!({"timeout_secs": 5})), Duration::from_secs(5));
    assert_eq!(
        background_timeout(&serde_json::json!({"timeout_secs": 3600})),
        Duration::from_secs(3600),
        "a background run may be given more than the default"
    );
}

#[tokio::test]
async fn a_background_command_that_hits_its_time_limit_reports_that() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    start(
        &state,
        &session,
        &bg_call("shell_exec", serde_json::json!({"command": "sleep 30", "timeout_secs": 1})),
    )
    .await;
    let report = wait_for_report(&state, &session, "shell_exec [task-1]").await;
    assert!(report.contains("failed") || report.contains("timed out"), "{report}");
    assert!(report.contains("1"), "it names the limit: {report}");
}

#[tokio::test]
async fn cancelling_a_background_command_kills_it_and_leaves_no_trace() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("late");
    let (state, session) = background_state(dir.path(), "ok").await;
    start(
        &state,
        &session,
        &bg_call(
            "shell_exec",
            serde_json::json!({"command": format!("sleep 3; touch {}", marker.display())}),
        ),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    state.session_manager.cancel_background_task(&session.id, "task-1").await.unwrap();
    tokio::time::sleep(Duration::from_millis(3600)).await;
    assert!(!marker.exists(), "the command did its work after it was cancelled");
    assert!(state.session_manager.list_background_tasks(&session.id).await.is_empty());
}

#[tokio::test]
async fn the_ninth_background_task_is_refused_and_the_message_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    for i in 1..=8 {
        let r = start(
            &state,
            &session,
            &bg_call("shell_exec", serde_json::json!({"command": "sleep 5"})),
        )
        .await;
        assert_eq!(r.content["task_id"], format!("task-{i}"), "{:?}", r.content);
    }
    let ninth =
        start(&state, &session, &bg_call("shell_exec", serde_json::json!({"command": "sleep 5"})))
            .await;
    assert!(ninth.is_error, "{:?}", ninth.content);
    let msg = ninth.content["error"].as_str().unwrap();
    assert!(msg.contains("8") && msg.contains("/task cancel"), "{msg}");
    assert_eq!(
        state.session_manager.list_background_tasks(&session.id).await.len(),
        8,
        "nothing was started"
    );
    // a finished task frees a slot
    state.session_manager.cancel_background_task(&session.id, "task-1").await.unwrap();
    let again =
        start(&state, &session, &bg_call("shell_exec", serde_json::json!({"command": "sleep 5"})))
            .await;
    assert!(!again.is_error, "{:?}", again.content);
    for i in 2..=9 {
        let _ =
            state.session_manager.cancel_background_task(&session.id, &format!("task-{i}")).await;
    }
}

#[tokio::test]
async fn the_limit_is_per_session_and_comes_from_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = background_state(dir.path(), "ok").await;
    state.config = Arc::new(crate::config::DriftConfig {
        max_background_tasks: Some(2),
        ..Default::default()
    });
    let other = state.session_manager.create_session("other".into()).await;
    for _ in 0..2 {
        assert!(
            !start(
                &state,
                &session,
                &bg_call("shell_exec", serde_json::json!({"command": "sleep 5"}))
            )
            .await
            .is_error
        );
    }
    assert!(
        start(&state, &session, &bg_call("shell_exec", serde_json::json!({"command": "sleep 5"})))
            .await
            .is_error,
        "the third is over a limit of 2"
    );
    assert!(
        !start(&state, &other, &bg_call("shell_exec", serde_json::json!({"command": "sleep 5"})))
            .await
            .is_error,
        "another session has its own count"
    );
    for s in [&session, &other] {
        for t in state.session_manager.list_background_tasks(&s.id).await {
            let _ = state.session_manager.cancel_background_task(&s.id, &t.id).await;
        }
    }
}

#[tokio::test]
async fn a_limit_of_zero_turns_background_runs_off() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = background_state(dir.path(), "ok").await;
    state.config = Arc::new(crate::config::DriftConfig {
        max_background_tasks: Some(0),
        ..Default::default()
    });
    let r =
        start(&state, &session, &bg_call("shell_exec", serde_json::json!({"command": "echo hi"})))
            .await;
    assert!(r.is_error);
    assert!(
        r.content["error"].as_str().unwrap().contains("max_background_tasks"),
        "{:?}",
        r.content
    );
}

/// Answers every permission question the same way and counts them.
struct CountingAsk {
    decision: drift_tools::PromptDecision,
    asked: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl drift_tools::PermissionPrompter for CountingAsk {
    async fn ask(
        &self,
        _call: &drift_tools::PromptedCall,
        _perm: &drift_core::permissions::Permission,
    ) -> drift_tools::PromptDecision {
        self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.decision.clone()
    }
}

async fn start_asking(
    state: &ServerState,
    session: &drift_core::Session,
    tc: &drift_provider::ToolCall,
    decision: drift_tools::PromptDecision,
) -> (ToolResult, usize) {
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let prompter = CountingAsk { decision, asked: asked.clone() };
    let overlay: crate::acp_permission::SessionOverlay =
        Arc::new(tokio::sync::Mutex::new(drift_tools::SessionPermissionOverlay::default()));
    let ask = AskResolution {
        base: &state.permissions.base,
        prompter: &prompter,
        overlay,
        plan_mode: false,
    };
    let result =
        AcpServer::execute_special_tool(state, &session.id, &None, &None, Some(&ask), None, tc)
            .await;
    (result, asked.load(std::sync::atomic::Ordering::SeqCst))
}

#[tokio::test]
async fn in_ask_mode_a_background_command_asks_once_at_launch_and_never_again() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    let tc = bg_call(
        "shell_exec",
        serde_json::json!({"command": "echo asked-once; sleep 0.3; echo done"}),
    );
    let (result, asked) =
        start_asking(&state, &session, &tc, drift_tools::PromptDecision::AllowOnce).await;
    assert!(!result.is_error, "{:?}", result.content);
    assert_eq!(asked, 1, "one question, at launch");
    let report = wait_for_report(&state, &session, "finished").await;
    assert!(report.contains("done"), "it ran to the end without asking again: {report}");
}

#[tokio::test]
async fn a_background_command_the_user_refuses_never_starts() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let (state, session) = background_state(dir.path(), "ok").await;
    let tc = bg_call(
        "shell_exec",
        serde_json::json!({"command": format!("touch {}", marker.display())}),
    );
    let (result, asked) =
        start_asking(&state, &session, &tc, drift_tools::PromptDecision::RejectOnce(None)).await;
    assert!(result.is_error, "{:?}", result.content);
    assert_eq!(asked, 1);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!marker.exists(), "a refused command must not have run");
    assert!(
        state.session_manager.list_background_tasks(&session.id).await.is_empty(),
        "and no task exists"
    );
}

#[tokio::test]
async fn in_enforce_mode_a_command_the_policy_does_not_allow_is_refused_at_launch() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("ran");
    let (mut state, session) = background_state(dir.path(), "ok").await;
    state.permissions = crate::acp_permission::PermissionRuntime::new(
        crate::config::PermissionMode::Enforce,
        drift_core::permissions::PermissionSet::new(),
    );
    let mut registry = ToolRegistry::new();
    registry.set_permissions(drift_core::permissions::PermissionSet::new());
    registry.register("shell_exec", drift_tools::ShellExecTool);
    state.tool_registry = Arc::new(registry);
    let tc = bg_call(
        "shell_exec",
        serde_json::json!({"command": format!("touch {}", marker.display())}),
    );
    let result = start(&state, &session, &tc).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        !marker.exists(),
        "the policy forbids it, so it must not run in the background either: {:?}",
        result.content
    );
}

#[tokio::test]
async fn the_worker_policy_can_still_forbid_a_tool_that_would_run_in_the_background() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = background_state(dir.path(), "ok").await;
    state.config = Arc::new(crate::config::DriftConfig {
        worker_policy: Some(Arc::new(drift_core::WorkerPolicy {
            disabled_tools: vec!["shell_exec".into()],
            ..Default::default()
        })),
        ..Default::default()
    });
    let tc = bg_call("shell_exec", serde_json::json!({"command": "echo hi"}));
    let result = start(&state, &session, &tc).await;
    assert!(result.is_error, "{:?}", result.content);
    assert!(state.session_manager.list_background_tasks(&session.id).await.is_empty());
}

#[tokio::test]
async fn background_runs_are_not_possible_from_inside_a_script() {
    // A script's `tools.shell_exec({ background: true })` is an ordinary inner call: the flag
    // must not start a detached task a script could multiply without bound. The command runs
    // inline, so the script has its output when the call returns.
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    let call = code_context(&state, dir.path());
    let names = vec!["shell_exec".to_string()];
    let out = crate::code_exec::run(
            &call,
            "const r = await tools.shell_exec({ command: 'echo inner', background: true }); return r.stdout.trim();",
            &names,
        )
        .await
        .expect("the call runs inline");
    assert_eq!(
        out.value,
        Some(serde_json::json!("inner")),
        "it ran inline and returned its output"
    );
    assert_eq!(out.tool_calls, 1);
    assert!(
        state.session_manager.list_background_tasks(&session.id).await.is_empty(),
        "no background task was created from inside a script"
    );
}

fn code_context(state: &ServerState, dir: &std::path::Path) -> crate::code_exec::CallContext {
    crate::code_exec::CallContext {
        state: state.clone(),
        session_context: drift_core::SessionContext::test(),
        ask: None,
        bypass: true,
        spill: crate::acp_server::ToolResultSpill::for_test(dir.join("spill"), 16 * 1024),
        client_invoker: None,
        sink: None,
        parent_tool_call_id: None,
    }
}

async fn start_code(
    state: &ServerState,
    session: &drift_core::Session,
    dir: &std::path::Path,
    args: serde_json::Value,
) -> ToolResult {
    let ctx = code_context(state, dir);
    let tc = bg_call("code_exec", args);
    AcpServer::execute_special_tool(state, &session.id, &None, &None, None, Some(&ctx), &tc).await
}

#[tokio::test]
async fn a_background_code_exec_returns_at_once_and_reports_what_the_script_printed() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    let began = std::time::Instant::now();
    let r = start_code(
            &state,
            &session,
            dir.path(),
            serde_json::json!({"source": "const r = await tools.shell_exec({ command: 'sleep 0.5; echo from-script' }); text(r.stdout.trim()); return 7;"}),
        )
        .await;
    assert!(began.elapsed() < Duration::from_secs(1), "it must not wait for the script");
    assert_eq!(r.content["status"], "started", "{:?}", r.content);
    let report = wait_for_report(&state, &session, "code_exec [task-1]").await;
    assert!(report.contains("from-script"), "what it printed: {report}");
    assert!(report.contains("returned: 7"), "what it returned: {report}");
    let tasks = state.session_manager.list_background_tasks(&session.id).await;
    assert_eq!(tasks[0].kind, "code_exec");
}

#[tokio::test]
async fn a_background_code_exec_that_throws_reports_the_failure() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    start_code(
        &state,
        &session,
        dir.path(),
        serde_json::json!({"source": "throw new Error('nope');"}),
    )
    .await;
    let report = wait_for_report(&state, &session, "failed").await;
    assert!(report.contains("nope"), "{report}");
}

#[tokio::test]
async fn a_background_code_exec_can_be_cancelled_and_stops_calling_tools() {
    // Each call appends a line to a log, so a call that ran after the cancel shows up as a line
    // count that is still growing, whatever the timing around the cancel was.
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("ticks.log");
    let (state, session) = background_state(dir.path(), "ok").await;
    let src = format!(
        "for (let i = 0; i < 40; i++) {{ await tools.shell_exec({{ command: 'sleep 0.2; echo t >> {}' }}); }}",
        log.display()
    );
    start_code(&state, &session, dir.path(), serde_json::json!({ "source": src })).await;
    tokio::time::sleep(Duration::from_millis(700)).await;
    state.session_manager.cancel_background_task(&session.id, "task-1").await.unwrap();
    let count = || std::fs::read_to_string(&log).map(|t| t.lines().count()).unwrap_or(0);
    // A call that was already past its `sleep` when the cancel arrived can still write once;
    // let that settle, then no further call may run.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let settled = count();
    assert!(settled >= 1, "the script was running before the cancel");
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(count(), settled, "the script went on calling tools after it was cancelled");
    assert!(settled < 10, "it was stopped early, not left to run its 40 calls: {settled}");
}

#[tokio::test]
async fn a_background_code_exec_respects_its_time_limit() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    start_code(
            &state,
            &session,
            dir.path(),
            serde_json::json!({"source": "while (true) { await tools.shell_exec({ command: 'sleep 0.1' }); }", "timeout_secs": 1}),
        )
        .await;
    let report = wait_for_report(&state, &session, "code_exec [task-1]").await;
    assert!(report.contains("stopped after 1 seconds"), "{report}");
}

#[tokio::test]
async fn a_background_code_exec_still_has_the_50_call_cap() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    start_code(
            &state,
            &session,
            dir.path(),
            serde_json::json!({"source": "for (let i = 0; i < 60; i++) { await tools.shell_exec({ command: 'true' }); }", "timeout_secs": 60}),
        )
        .await;
    let report = wait_for_report(&state, &session, "code_exec [task-1]").await;
    assert!(report.contains("50"), "the cap still applies in the background: {report}");
}

#[tokio::test]
async fn a_background_code_exec_without_a_script_context_is_refused_not_started() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    let tc = bg_call("code_exec", serde_json::json!({"source": "return 1;"}));
    let r =
        AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, None, &tc).await;
    assert!(r.is_error, "{:?}", r.content);
    assert!(state.session_manager.list_background_tasks(&session.id).await.is_empty());
}

#[tokio::test]
async fn stopping_all_background_tasks_kills_the_commands_of_every_session() {
    let dir = tempfile::tempdir().unwrap();
    let (state, one) = background_state(dir.path(), "ok").await;
    let two = state.session_manager.create_session("two".into()).await;
    let (m1, m2) = (dir.path().join("late1"), dir.path().join("late2"));
    for (sess, marker) in [(&one, &m1), (&two, &m2)] {
        let tc = bg_call(
            "shell_exec",
            serde_json::json!({"command": format!("sleep 2; touch {}", marker.display())}),
        );
        assert_eq!(start(&state, sess, &tc).await.content["status"], "started");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(state.session_manager.cancel_every_background_task().await, 2);
    tokio::time::sleep(Duration::from_millis(2600)).await;
    assert!(!m1.exists() && !m2.exists(), "a command outlived the process it belonged to");
}

#[tokio::test]
async fn closing_a_session_kills_its_background_commands_and_only_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let (state, closing) = background_state(dir.path(), "ok").await;
    let staying = state.session_manager.create_session("staying".into()).await;
    let (m_close, m_stay) = (dir.path().join("closed"), dir.path().join("stayed"));
    let c = bg_call(
        "shell_exec",
        serde_json::json!({"command": format!("sleep 1.5; touch {}", m_close.display())}),
    );
    let t = bg_call(
        "shell_exec",
        serde_json::json!({"command": format!("sleep 1.5; touch {}", m_stay.display())}),
    );
    start(&state, &closing, &c).await;
    start(&state, &staying, &t).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    state.session_manager.cancel_all_background_tasks(&closing.id).await;
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert!(!m_close.exists(), "the closed session's command kept running");
    assert!(m_stay.exists(), "another session's command was killed too");
}

#[tokio::test]
async fn a_call_without_the_flag_still_runs_in_the_foreground_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    let tc = drift_provider::ToolCall {
        id: Some("c".into()),
        name: "shell_exec".into(),
        arguments: serde_json::json!({"command": "echo hi", "background": "true"}),
    };
    assert!(!drift_tools::is_special_tool("shell_exec"), "shell_exec itself is not a special tool");
    assert!(!crate::background_exec::wants_background(&tc.name, &tc.arguments));
    assert!(state.session_manager.list_background_tasks(&session.id).await.is_empty());
}

// ---- emitters --------------------------------------------------------------------------

async fn user_messages(state: &ServerState, session: &drift_core::Session) -> Vec<String> {
    state
        .session_manager
        .get_messages(&session.id)
        .await
        .unwrap()
        .iter()
        .filter_map(|m| match m {
            Message::User(u) => Some(u.content.to_string()),
            _ => None,
        })
        .collect()
}

async fn running(state: &ServerState, session: &drift_core::Session) -> usize {
    let tasks = state.session_manager.list_background_tasks(&session.id).await;
    tasks.iter().filter(|t| t.status == drift_core::BackgroundTaskStatus::Running).count()
}

fn emitter(tool: &str, args: serde_json::Value) -> drift_provider::ToolCall {
    let mut call = bg_call(tool, args);
    call.arguments["emitter"] = serde_json::json!(true);
    call
}

#[tokio::test]
async fn an_emitter_wakes_the_model_while_it_runs_and_ends_at_its_condition() {
    let dir = tempfile::tempdir().unwrap();
    let (mut state, session) = background_state(dir.path(), "").await;
    let reply = |text: &str| GenerateResponse { text: text.into(), ..Default::default() };
    state.provider =
        Arc::new(Mutex::new(MockProvider::new(vec![reply("saw one"), reply("saw the end")])));
    let go = dir.path().join("go");
    let command = format!(
        "echo one; while [ ! -e {} ]; do sleep 0.05; done; echo two; echo BUILD OK; sleep 60; echo late",
        go.display()
    );
    let result = start(
        &state,
        &session,
        &emitter(
            "shell_exec",
            serde_json::json!({ "command": command, "until": "^BUILD", "emit_every_secs": 1 }),
        ),
    )
    .await;
    assert_eq!(result.content["status"], "started", "{:?}", result.content);

    let first = wait_for_report(&state, &session, "message 1").await;
    assert!(first.contains("1 line") && first.ends_with("\none"), "{first}");
    assert_eq!(running(&state, &session).await, 1, "it goes on");
    std::fs::write(&go, "").unwrap();
    let last = wait_for_report(&state, &session, "ended: condition met").await;
    assert!(last.contains("Matched: BUILD OK") && last.contains("\ntwo\n"), "{last}");
    assert!(!last.contains("late"), "{last}");
    assert_eq!(running(&state, &session).await, 0);
    for _ in 0..400 {
        let messages = state.session_manager.get_messages(&session.id).await.unwrap();
        let said = |text: &str| messages.iter().any(|m| format!("{m:?}").contains(text));
        if said("saw one") && said("saw the end") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("the model was not woken for each message");
}

#[tokio::test]
async fn an_emitter_that_fails_says_so_with_its_error() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    let call =
        emitter("shell_exec", serde_json::json!({"command": "echo no such topic >&2; exit 4"}));
    start(&state, &session, &call).await;
    let last = wait_for_report(&state, &session, "ended: exit code 4").await;
    assert!(last.contains("no such topic") && last.contains("Report the error"), "{last}");
}

#[tokio::test]
async fn a_script_can_be_an_emitter() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    let args = serde_json::json!({
        "source": "text('one'); await tools.shell_exec({ command: 'true' }); text('two'); return 7;",
        "emitter": true
    });
    start_code(&state, &session, dir.path(), args).await;
    let last = wait_for_report(&state, &session, "ended: the program ended").await;
    assert!(last.contains("one\ntwo") && last.contains("returned: 7"), "{last}");
}

#[tokio::test]
async fn stopping_an_emitter_kills_its_command_and_only_the_users_stop_leaves_a_note() {
    for by_user in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = background_state(dir.path(), "ok").await;
        let marker = dir.path().join("late");
        let command = format!("sleep 1.5; touch {}", marker.display());
        start(&state, &session, &emitter("shell_exec", serde_json::json!({"command": command})))
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        if by_user {
            AcpServer::cancel_task_for_user(&state, &session.id, "task-1").await.unwrap();
        } else {
            let stop = |id: &str| ToolCall {
                id: Some("s".into()),
                name: "task_stop".into(),
                arguments: serde_json::json!({ "task_id": id }),
            };
            let wrong = start(&state, &session, &stop("task-9")).await;
            assert!(wrong.is_error && format!("{:?}", wrong.content).contains("task-1"));
            assert_eq!(start(&state, &session, &stop("task-1")).await.content["status"], "stopped");
        }
        tokio::time::sleep(Duration::from_millis(1800)).await;
        assert!(!marker.exists(), "the command went on");
        AcpServer::report_lost_emitters(&state, &session.id).await;
        let messages = user_messages(&state, &session).await;
        assert_eq!(messages.len(), usize::from(by_user), "{messages:?}");
        if by_user {
            assert!(messages[0].contains("stopped by the user"), "{messages:?}");
            assert!(!state.session_manager.has_pending_followup(&session.id), "it wakes nobody");
        }
    }
}

#[tokio::test]
async fn the_model_is_told_once_of_emitters_that_a_restart_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    start(&state, &session, &emitter("shell_exec", serde_json::json!({"command": "sleep 60"})))
        .await;
    AcpServer::report_lost_emitters(&state, &session.id).await;
    assert!(user_messages(&state, &session).await.is_empty(), "it still runs");

    state.session_manager.cancel_every_background_task().await; // as a process that exits does
    AcpServer::report_lost_emitters(&state, &session.id).await;
    AcpServer::report_lost_emitters(&state, &session.id).await;
    let messages = user_messages(&state, &session).await;
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert!(messages[0].contains("task-1") && messages[0].contains("sleep 60"), "{messages:?}");
}

#[tokio::test]
async fn a_wrong_emitter_starts_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let (state, session) = background_state(dir.path(), "ok").await;
    for call in [
        emitter("shell_exec", serde_json::json!({"command": "true", "until": "("})),
        emitter("script_exec", serde_json::json!({"source": "1"})),
        bg_call("shell_exec", serde_json::json!({"command": "true", "until": "x"})),
    ] {
        let result = start(&state, &session, &call).await;
        assert!(result.is_error, "{:?}", result.content);
    }
    assert!(state.session_manager.list_background_tasks(&session.id).await.is_empty());
}
