use super::*;

/// A blocking tool that records whether it was told to stop, and waits long enough to be.
struct SlowCancellable {
    saw_cancel: Arc<std::sync::atomic::AtomicBool>,
    finished: Arc<std::sync::atomic::AtomicBool>,
}

impl DriftTool for SlowCancellable {
    fn name(&self) -> &str {
        "slow_cancellable"
    }
    fn description(&self) -> &str {
        "waits"
    }
    fn execute(
        &self,
        _input: &Value,
        _ctx: &SessionContext,
    ) -> Result<Value, Box<dyn Error + Send + Sync>> {
        for _ in 0..200 {
            if drift_tools::cancel::is_cancelled() {
                self.saw_cancel.store(true, std::sync::atomic::Ordering::SeqCst);
                return Err("cancelled".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.finished.store(true, std::sync::atomic::Ordering::SeqCst);
        Ok(serde_json::json!({}))
    }
}

#[tokio::test]
async fn cancelling_the_turn_tells_a_running_blocking_tool_to_stop() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let saw = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let mut registry = ToolRegistry::new();
    registry.register(
        "slow_cancellable",
        SlowCancellable { saw_cancel: saw.clone(), finished: finished.clone() },
    );
    let registry = Arc::new(registry);
    let calls = vec![ToolCall {
        name: "slow_cancellable".to_string(),
        arguments: serde_json::json!({}),
        id: Some("c".into()),
    }];
    // What `session/cancel` does to the turn: the future running the tools is dropped.
    let running = AcpServer::execute_tool_calls(&registry, &calls, None, SessionContext::test());
    let _ = tokio::time::timeout(Duration::from_millis(150), running).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(saw.load(Ordering::SeqCst), "the tool was told the call had been abandoned");
    assert!(!finished.load(Ordering::SeqCst), "and so it did not run to completion");
}

#[tokio::test]
async fn a_tool_the_model_calls_directly_is_stopped_when_the_turn_is_cancelled() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let saw = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    let mut state = tests_support::state();
    let mut registry = ToolRegistry::new();
    registry.register(
        "slow_cancellable",
        SlowCancellable { saw_cancel: saw.clone(), finished: finished.clone() },
    );
    state.tool_registry = Arc::new(registry);
    let list = AcpServer::build_llm_tool_list(&state, None, SessionContext::test()).await;
    let tool = list.tools.lock().unwrap().remove(0);
    let call = tool.execute.call(aisdk::core::tools::ToolContext::default(), serde_json::json!({}));
    // What `session/cancel` does to the generation that is running the tool.
    let _ = tokio::time::timeout(Duration::from_millis(150), call).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(saw.load(Ordering::SeqCst), "the tool was told the call had been abandoned");
    assert!(!finished.load(Ordering::SeqCst));
}

#[test]
fn effective_tool_timeout_uses_default_when_call_requests_none() {
    let timeout = AcpServer::effective_tool_timeout(
        Duration::from_secs(30),
        &serde_json::json!({ "command": "echo hi" }),
    );
    assert_eq!(timeout, Duration::from_secs(30));
}

#[test]
fn effective_tool_timeout_extends_past_the_default_when_the_call_requests_longer() {
    // A call requesting more than the outer default (e.g. shell_exec's
    // own timeout_secs, default 120s) must not be truncated by the
    // outer wrapper's shorter default.
    let timeout = AcpServer::effective_tool_timeout(
        Duration::from_secs(30),
        &serde_json::json!({ "command": "sleep 60", "timeout_secs": 120 }),
    );
    assert_eq!(timeout, Duration::from_secs(120));
}

#[test]
fn effective_tool_timeout_honors_a_shorter_request_than_the_default() {
    // A call explicitly requesting a *shorter* timeout than the outer
    // default must get exactly that shorter timeout, not have it
    // silently overridden back up to the default -- an explicit
    // per-call timeout_secs always takes priority over the default,
    // whether it asks for more time or less.
    let timeout = AcpServer::effective_tool_timeout(
        Duration::from_secs(30),
        &serde_json::json!({ "command": "echo hi", "timeout_secs": 5 }),
    );
    assert_eq!(timeout, Duration::from_secs(5));
}

#[test]
fn effective_tool_timeout_ignores_a_non_numeric_timeout_secs() {
    let timeout = AcpServer::effective_tool_timeout(
        Duration::from_secs(30),
        &serde_json::json!({ "timeout_secs": "not-a-number" }),
    );
    assert_eq!(timeout, Duration::from_secs(30));
}

#[tokio::test]
async fn a_tool_s_own_longer_timeout_secs_is_not_truncated_by_the_outer_default() {
    // Regression test for the outer per-call wrapper silently truncating
    // a tool's own longer, explicitly-requested timeout: a call whose
    // own `timeout_secs` asks for more time than the outer default must
    // actually get that much time, not be killed at the shorter default.
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SlowTool {
        started: Arc<AtomicBool>,
    }

    impl DriftTool for SlowTool {
        fn name(&self) -> &str {
            "slow_tool"
        }

        fn description(&self) -> &str {
            "Sleeps longer than the outer default timeout but within its own timeout_secs"
        }

        fn execute(
            &self,
            _input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            self.started.store(true, Ordering::SeqCst);
            // Longer than the 1s outer default used below, but within
            // the call's own requested 5s timeout_secs.
            std::thread::sleep(std::time::Duration::from_millis(1500));
            Ok(serde_json::json!({ "done": true }))
        }
    }

    let started = Arc::new(AtomicBool::new(false));
    let mut registry = ToolRegistry::new();
    registry.register("slow_tool", SlowTool { started: started.clone() });
    let registry = Arc::new(registry);

    let tool_calls = vec![ToolCall {
        name: "slow_tool".to_string(),
        arguments: serde_json::json!({ "timeout_secs": 5 }),
        id: Some("call-slow-1".to_string()),
    }];

    // The outer default (1s) alone would kill this call before it
    // finishes; the call's own timeout_secs (5s) must let it complete.
    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &tool_calls,
        None,
        false,
        None,
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        None,
    )
    .await;

    assert_eq!(results.len(), 1);
    assert!(started.load(Ordering::SeqCst), "the tool must have started running");
    assert!(!results[0].is_error, "the call must succeed, not time out: {:?}", results[0]);
    assert_eq!(results[0].content, serde_json::json!({ "done": true }));
}

/// Regression test: `execute_tool_calls_inner`'s registry-static
/// fallback (taken when `ask` is `None`, i.e. no interactive prompter --
/// true for both `Enforce` and `Bypass`) must consult an explicit
/// allow-everything set when `bypass` is `true`, not fall through to
/// the registry's own configured policy -- which reflects only the
/// server-wide default at process startup and has no way to know a
/// session later switched to `bypass` via `session/set_mode`.
#[tokio::test]
async fn bypass_flag_authorizes_a_call_the_registry_s_static_policy_would_deny() {
    struct DeniedTool;
    impl DriftTool for DeniedTool {
        fn name(&self) -> &str {
            "denied_tool"
        }
        fn description(&self) -> &str {
            "requires a permission the registry's static policy always denies"
        }
        fn required_permissions(
            &self,
            _input: &Value,
            _ctx: &SessionContext,
        ) -> Vec<drift_core::permissions::Permission> {
            vec![drift_core::permissions::Permission::ShellExec("echo hi".to_string())]
        }
        fn execute(
            &self,
            _input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({ "ran": true }))
        }
    }

    let mut registry = ToolRegistry::new();
    registry.register("denied_tool", DeniedTool);
    // No allow patterns at all: the registry's own static policy denies
    // every permissioned call when consulted directly.
    registry.set_permissions(drift_core::permissions::PermissionSet::new());
    let registry = Arc::new(registry);

    let calls = vec![ToolCall {
        name: "denied_tool".to_string(),
        arguments: json!({}),
        id: Some("c1".to_string()),
    }];

    let denied = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        false,
        None,
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        None,
    )
    .await;
    assert!(
        denied[0].is_error,
        "without the bypass flag, the registry's static policy must still deny: {:?}",
        denied[0]
    );

    let allowed = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &calls,
        None,
        true,
        None,
        SessionContext::test(),
        None,
        Duration::from_secs(1),
        None,
    )
    .await;
    assert!(
        !allowed[0].is_error,
        "with the bypass flag, the call must be authorized regardless of the registry's \
             static policy: {:?}",
        allowed[0]
    );
    assert_eq!(allowed[0].content, json!({ "ran": true }));
}

#[tokio::test]
async fn a_tool_s_own_shorter_timeout_secs_is_honored_not_overridden_by_the_default() {
    // Regression test for the reported bug: an agent explicitly
    // requesting a shorter timeout_secs than the outer default (e.g.
    // 15s against a 30s default) must have that shorter timeout
    // actually enforced, not silently stretched back up to the outer
    // default. Here a 1s outer default and an explicit 200ms
    // timeout_secs must kill a tool that runs for 1.5s well before the
    // outer default's own 1s would have.
    use std::sync::atomic::{AtomicBool, Ordering};

    struct SlowTool {
        started: Arc<AtomicBool>,
    }

    impl DriftTool for SlowTool {
        fn name(&self) -> &str {
            "slow_tool"
        }

        fn description(&self) -> &str {
            "Sleeps longer than its own short timeout_secs"
        }

        fn execute(
            &self,
            _input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            self.started.store(true, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(1500));
            Ok(serde_json::json!({ "done": true }))
        }
    }

    let started = Arc::new(AtomicBool::new(false));
    let mut registry = ToolRegistry::new();
    registry.register("slow_tool", SlowTool { started: started.clone() });
    let registry = Arc::new(registry);

    let tool_calls = vec![ToolCall {
        name: "slow_tool".to_string(),
        arguments: serde_json::json!({ "timeout_secs": 1 }),
        id: Some("call-slow-2".to_string()),
    }];

    let start = std::time::Instant::now();
    let results = AcpServer::execute_tool_calls_inner(
        &registry,
        None,
        &tool_calls,
        None,
        false,
        None,
        SessionContext::test(),
        None,
        Duration::from_secs(30),
        None,
    )
    .await;
    let elapsed = start.elapsed();

    assert_eq!(results.len(), 1);
    assert!(
        results[0].is_error,
        "the call's own shorter timeout_secs must fire, not the 30s default: {:?}",
        results[0]
    );
    assert!(
        results[0].content["error"].as_str().unwrap().contains("timed out"),
        "got: {:?}",
        results[0]
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "must time out at ~1s per the call's own timeout_secs, not wait for the 30s \
             default (took {elapsed:?})"
    );
}
