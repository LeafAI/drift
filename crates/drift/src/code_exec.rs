//! `code_exec`: run a model-written script that calls other tools, and hand back only what it printed.
//!
//! A script can compute (strings, arrays, JSON, loops) but can act on the world only through
//! `tools.NAME({...})`, and every one of those calls is made through the same path as a tool call the
//! model makes directly: the worker policy, `PreToolUse` hooks, the session's permission mode and any
//! approval prompt, the session's working directory, result spilling, and client-side tools. A script
//! therefore has no permission a direct call would not have.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use drift_core::TrajectoryEvent;
use drift_provider::{ToolCall, ToolResult};
use drift_script::{DriftValue, Interpreter, NativeFn, ScriptParser, THROW_KEY};
use drift_script_stdlib::BindingRegistry;

use crate::acp_server::{AcpServer, AskResolution, ServerState, ToolResultSpill};

/// Tools a script may not call: itself (runaway recursion) and the ones that start other agents or
/// talk to the user, which a script has no business doing unattended.
const NOT_CALLABLE: &[&str] = &[
    "code_exec",
    "agent",
    "delegate",
    "delegation_check",
    "ask_user",
    "agent_open",
    "agent_session",
    "agent_prompt",
    "agent_close",
    "agent_peers",
    "prompt",
    "session_list",
];

/// What a finished script produced.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CodeOutput {
    pub text: String,
    pub value: Option<serde_json::Value>,
    pub tool_calls: usize,
    pub truncated: bool,
}

/// Everything a script's `tools.*` calls need, captured once per `code_exec` call.
#[derive(Clone)]
pub(crate) struct CallContext {
    pub state: ServerState,
    pub session_context: drift_core::SessionContext,
    pub ask: Option<AskOwned>,
    pub bypass: bool,
    pub spill: ToolResultSpill,
    pub client_invoker: Option<Arc<dyn drift_tools::ClientToolInvoker>>,
    /// Where the client is told about each inner call; `None` with no live connection.
    ///
    /// Held weakly. A function a script declares closes over the script's scope, which holds this
    /// context, and that cycle is never freed; a strong sender here would then keep the turn's
    /// notification channel open forever, and the turn waits for that channel to close before it
    /// answers the prompt.
    pub sink: Option<
        tokio::sync::mpsc::WeakUnboundedSender<
            agent_client_protocol::schema::v1::SessionNotification,
        >,
    >,
    /// The id of the `code_exec` call this script belongs to. Each inner call's own id is derived
    /// from it, and it is what a client nests the inner calls under.
    pub parent_tool_call_id: Option<String>,
}

/// The owned parts of an [`AskResolution`], which borrows; rebuilt for each inner call.
#[derive(Clone)]
pub(crate) struct AskOwned {
    pub prompter: Arc<dyn drift_tools::PermissionPrompter>,
    pub overlay: crate::acp_permission::SessionOverlay,
    pub plan_mode: bool,
}

fn thrown(message: &str) -> DriftValue {
    let mut error = HashMap::new();
    error.insert("name".to_string(), DriftValue::String(Arc::new("Error".into())));
    error.insert("message".to_string(), DriftValue::String(Arc::new(message.to_string())));
    let mut wrapper = HashMap::new();
    wrapper.insert(THROW_KEY.to_string(), DriftValue::Object(error));
    DriftValue::Object(wrapper)
}

fn to_json(value: &DriftValue) -> serde_json::Value {
    drift_script_ai::mcp::drift_value_to_json(value)
}

fn from_json(value: &serde_json::Value) -> DriftValue {
    drift_script_ai::mcp::json_to_drift_value(value)
}

/// Raises the script's stop flag when it goes out of scope, however `run` is left: it finished, it
/// failed, it timed out, or the turn was cancelled and the whole future was dropped. Tasks an `async`
/// function started and left running check the flag, so none of them can keep calling tools.
struct StopOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Output a script accumulates with `text(...)`, bounded.
#[derive(Default)]
struct Printed {
    buffer: String,
    truncated: bool,
}

impl Printed {
    fn push(&mut self, piece: &str) {
        if self.truncated {
            return;
        }
        let room = drift_tools::MAX_OUTPUT_BYTES.saturating_sub(self.buffer.len());
        if piece.len() < room {
            self.buffer.push_str(piece);
            self.buffer.push('\n');
        } else {
            let mut end = room;
            while end > 0 && !piece.is_char_boundary(end) {
                end -= 1;
            }
            self.buffer.push_str(&piece[..end]);
            self.buffer.push_str("\n[output cut: more than 16 KB]");
            self.truncated = true;
        }
    }
}

fn display(value: &DriftValue) -> String {
    match value {
        DriftValue::String(s) => s.to_string(),
        DriftValue::Undefined => "undefined".to_string(),
        other => to_json(other).to_string(),
    }
}

impl CallContext {
    /// The id inner call number `index` (1-based) is known by: unique within the session, and
    /// recognisably the script's.
    fn inner_call_id(&self, index: usize) -> Option<String> {
        self.parent_tool_call_id.as_ref().map(|parent| format!("{parent}.{index}"))
    }

    /// Runs one tool call exactly as the turn loop would, and reports it exactly as the turn loop
    /// reports a direct one: the client sees it start and finish (with the diff, for a file
    /// change), the trajectory records it, and a change is kept for a reloaded session. The only
    /// difference is that every report names the script call it was made from.
    async fn call_tool(
        &self,
        name: &str,
        arguments: serde_json::Value,
        index: usize,
    ) -> ToolResult {
        let call = ToolCall { name: name.to_string(), arguments, id: self.inner_call_id(index) };
        let parent = self.parent_tool_call_id.as_deref();
        let session_id = &self.session_context.session_id;
        let sink = self.live_sink();
        crate::acp_server::send_tool_call_started_under(session_id, &call, parent, &sink);
        self.record_use(&call).await;

        let result = self.execute(&call).await;

        let change = AcpServer::claim_file_change(
            &self.state,
            session_id,
            &result,
            std::slice::from_ref(&call),
        );
        crate::acp_server::send_tool_call_completed_under(
            session_id,
            &result,
            change.as_ref(),
            parent,
            &sink,
        );
        self.record_result(&result).await;
        self.keep_change(&result, change.as_ref()).await;
        result
    }

    /// A sender for this call's reports, held only for the call. `None` when the turn has ended and
    /// its channel is closed, or there was never a connection.
    fn live_sink(
        &self,
    ) -> Option<
        tokio::sync::mpsc::UnboundedSender<agent_client_protocol::schema::v1::SessionNotification>,
    > {
        self.sink.as_ref().and_then(tokio::sync::mpsc::WeakUnboundedSender::upgrade)
    }

    /// The execution itself: policy first, then the shared path with the turn's own approval, hook
    /// and bypass settings.
    async fn execute(&self, call: &ToolCall) -> ToolResult {
        if let Some(refusal) = AcpServer::policy_refusal(&self.state, &call.name) {
            return ToolResult {
                name: call.name.clone(),
                content: serde_json::json!({ "error": refusal }),
                is_error: true,
                id: call.id.clone(),
            };
        }
        let ask = self.ask.as_ref().map(|owned| AskResolution {
            base: &self.state.permissions.base,
            prompter: owned.prompter.as_ref(),
            overlay: owned.overlay.clone(),
            plan_mode: owned.plan_mode,
        });
        // The shared path spills an oversized result to a file and returns the pointer, so a script
        // gets the same small result the model would, never the full payload.
        let mut results = AcpServer::execute_tool_calls_with_hooks(
            &self.state.tool_registry,
            &self.state.mcp_client_manager,
            std::slice::from_ref(call),
            ask.as_ref(),
            self.bypass,
            Some(&self.spill),
            self.session_context.clone(),
            &self.state.hooks,
            self.state.default_tool_timeout,
            self.client_invoker.clone(),
        )
        .await;
        results.pop().unwrap_or_else(|| ToolResult {
            name: call.name.clone(),
            content: serde_json::json!({ "error": "the tool produced no result" }),
            is_error: true,
            id: call.id.clone(),
        })
    }

    async fn record_use(&self, call: &ToolCall) {
        let event = TrajectoryEvent::ToolUse {
            timestamp: chrono::Utc::now().to_rfc3339(),
            tool_name: call.name.clone(),
            arguments: call.arguments.clone(),
            tool_call_id: call.id.clone(),
            parent_tool_call_id: self.parent_tool_call_id.clone(),
        };
        self.record(event).await;
    }

    async fn record_result(&self, result: &ToolResult) {
        let event = TrajectoryEvent::ToolResult {
            timestamp: chrono::Utc::now().to_rfc3339(),
            tool_name: result.name.clone(),
            content: result.content.clone(),
            is_error: result.is_error,
            tool_call_id: result.id.clone(),
            parent_tool_call_id: self.parent_tool_call_id.clone(),
        };
        self.record(event).await;
    }

    async fn record(&self, event: TrajectoryEvent) {
        let session_id = &self.session_context.session_id;
        if let Err(e) = self.state.session_manager.record_event(session_id, event).await {
            tracing::warn!(
                "Failed to record a script's tool call for session {}: {e}",
                session_id.0
            );
        }
    }

    /// Keeps the file change a call made so a reloaded session shows the same diff.
    async fn keep_change(&self, result: &ToolResult, change: Option<&drift_tools::ChangeReport>) {
        let Some(report) = persistable_change(result, change) else { return };
        let session_id = &self.session_context.session_id;
        let id = crate::acp_server::acp_tool_call_id(&result.id, &result.name);
        let record = crate::tool_diff::to_record(id.0.as_ref(), report);
        if let Err(e) = self.state.session_manager.record_change(session_id, record).await {
            tracing::warn!("Failed to persist file change for session {}: {e}", session_id.0);
        }
    }
}

/// The change to keep for a reloaded session: the one a call made, unless the call failed (a failed
/// call changed nothing, whatever the recorder holds).
fn persistable_change<'a>(
    result: &ToolResult,
    change: Option<&'a drift_tools::ChangeReport>,
) -> Option<&'a drift_tools::ChangeReport> {
    change.filter(|_| !result.is_error)
}

fn tools_object(
    ctx: &CallContext,
    names: &[String],
    calls: Arc<AtomicUsize>,
    deadline: Instant,
    stopped: Arc<std::sync::atomic::AtomicBool>,
) -> HashMap<String, DriftValue> {
    let mut object = HashMap::new();
    for name in names {
        if NOT_CALLABLE.contains(&name.as_str()) {
            continue;
        }
        let tool = name.clone();
        let ctx = ctx.clone();
        let calls = calls.clone();
        let stopped = stopped.clone();
        let f: NativeFn = Arc::new(move |args| {
            let (tool, ctx, calls, stopped) =
                (tool.clone(), ctx.clone(), calls.clone(), stopped.clone());
            Box::pin(async move {
                if stopped.load(Ordering::SeqCst) {
                    return thrown("this script has ended");
                }
                let index = calls.fetch_add(1, Ordering::SeqCst) + 1;
                if index > drift_tools::MAX_TOOL_CALLS {
                    return thrown(&format!(
                        "this script has used its {} tool calls; end it and summarise",
                        drift_tools::MAX_TOOL_CALLS
                    ));
                }
                if Instant::now() >= deadline {
                    return thrown("this script ran out of time");
                }
                let arguments = match args.first() {
                    None | Some(DriftValue::Undefined) | Some(DriftValue::Null) => {
                        serde_json::json!({})
                    }
                    Some(v @ DriftValue::Object(_)) => to_json(v),
                    Some(_) => {
                        return thrown(&format!(
                            "tools.{tool}: pass ONE object holding the parameters, for example \
                             tools.{tool}({{ name: value }})"
                        ));
                    }
                };
                // Raced against the stop flag: when the script is stopped (cancelled, timed out or
                // finished) a call that is already running is dropped, which tells a blocking tool
                // such as `shell_exec` to kill its process instead of finishing unseen.
                let result = tokio::select! {
                    biased;
                    () = wait_until_stopped(&stopped) => {
                        return thrown("this script was stopped");
                    }
                    result = ctx.call_tool(&tool, arguments, index) => result,
                };
                if result.is_error {
                    thrown(&error_text(&result.content))
                } else {
                    from_json(&result.content)
                }
            })
        });
        object.insert(drift_tools::js_name(name), DriftValue::NativeFunction(f));
    }
    object
}

/// Resolves once `flag` is raised. The flag is a plain atomic (the interpreter's own stop flag), so
/// this polls it; the poll is cheap and only runs while a tool call is in flight.
async fn wait_until_stopped(flag: &std::sync::atomic::AtomicBool) {
    while !flag.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn error_text(content: &serde_json::Value) -> String {
    match content.get("error") {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
        None => content.to_string(),
    }
}

/// [`run_within`] with the default 120 seconds, for tests that do not care about the budget.
#[cfg(test)]
pub(crate) async fn run(
    ctx: &CallContext,
    source: &str,
    tool_names: &[String],
) -> Result<CodeOutput, String> {
    run_within(ctx, source, tool_names, Duration::from_secs(drift_tools::MAX_SECONDS), None).await
}

/// How long a foreground `code_exec` call may run: the `timeout_secs` it asks for when that is
/// shorter than the default, the default otherwise. A foreground script cannot be given more than
/// the default (the turn is waiting on it); only a background run can.
pub(crate) fn foreground_budget(arguments: &serde_json::Value) -> Duration {
    let default = Duration::from_secs(drift_tools::MAX_SECONDS);
    match arguments.get("timeout_secs").and_then(|v| v.as_u64()).filter(|&s| s > 0) {
        Some(asked) => Duration::from_secs(asked).min(default),
        None => default,
    }
}

/// Runs `source` and returns what it printed and returned, within `budget`. Never panics and never
/// runs past the budget: a script that loops forever is stopped by the deadline. A foreground call
/// keeps the 120 seconds; a background one may ask for more. The cap on tool calls is the same
/// either way. With `emit`, what the script prints goes there and is not kept.
pub(crate) async fn run_within(
    ctx: &CallContext,
    source: &str,
    tool_names: &[String],
    budget: Duration,
    emit: Option<tokio::sync::mpsc::Sender<String>>,
) -> Result<CodeOutput, String> {
    let stmts = ScriptParser::allowing_top_level_return().parse(source).map_err(|e| {
        crate::code_exec_hints::with_hint(format!("could not parse the script: {e}"))
    })?;

    let printed = Arc::new(std::sync::Mutex::new(Printed::default()));
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();

    let mut interpreter = Interpreter::new();
    BindingRegistry::pure().register_to(&interpreter);
    let env = interpreter.env();
    let stopped = env.stop_handle();
    let _stop_when_done = StopOnDrop(stopped.clone());
    env.define_const(
        "tools".to_string(),
        DriftValue::Object(tools_object(ctx, tool_names, calls.clone(), started + budget, stopped)),
    );
    let sink = printed.clone();
    let text: NativeFn = Arc::new(move |args| {
        let (sink, emit) = (sink.clone(), emit.clone());
        Box::pin(async move {
            let piece = args.first().map(display).unwrap_or_default();
            if let Some(emit) = emit {
                let _ = emit.send(piece).await; // closed: the emitter is over
                return DriftValue::Undefined;
            }
            if let Ok(mut p) = sink.lock() {
                p.push(&piece);
            }
            DriftValue::Undefined
        })
    });
    env.define_const("text".to_string(), DriftValue::NativeFunction(text));
    let listed: Vec<DriftValue> = tool_names
        .iter()
        .filter(|n| !NOT_CALLABLE.contains(&n.as_str()))
        .map(|n| DriftValue::String(Arc::new(drift_tools::js_name(n))))
        .collect();
    env.define_const("ALL_TOOLS".to_string(), DriftValue::Array(listed));

    let outcome = tokio::time::timeout(budget, interpreter.evaluate_script(&stmts)).await;
    let tool_calls = calls.load(Ordering::SeqCst).min(drift_tools::MAX_TOOL_CALLS);
    let (text, truncated) = match printed.lock() {
        Ok(p) => (p.buffer.trim_end().to_string(), p.truncated),
        Err(poisoned) => (poisoned.into_inner().buffer.clone(), true),
    };
    match outcome {
        Err(_) => Err(format!(
            "the script was stopped after {} seconds; output so far:\n{text}",
            budget.as_secs()
        )),
        Ok(Err(e)) => Err(crate::code_exec_hints::with_hint(describe_failure(&e, &text))),
        Ok(Ok(value)) => {
            let value = match value {
                DriftValue::Undefined | DriftValue::Null => None,
                other => Some(to_json(&other)),
            };
            Ok(CodeOutput { text, value, tool_calls, truncated })
        }
    }
}

fn describe_failure(error: &drift_script::RuntimeError, printed: &str) -> String {
    let message = match error {
        drift_script::RuntimeError::User(v) => format!("uncaught error: {}", error_value_text(v)),
        other => other.to_string(),
    };
    if printed.is_empty() {
        message
    } else {
        format!("{message}\noutput before the error:\n{printed}")
    }
}

fn error_value_text(value: &DriftValue) -> String {
    match value {
        DriftValue::Object(map) => match map.get("message") {
            Some(DriftValue::String(s)) => s.to_string(),
            _ => to_json(value).to_string(),
        },
        other => display(other),
    }
}

/// The tool result the model sees for a finished script.
pub(crate) fn into_result(call: &ToolCall, outcome: Result<CodeOutput, String>) -> ToolResult {
    match outcome {
        Ok(out) => {
            let mut content = serde_json::Map::new();
            content.insert("output".into(), serde_json::Value::String(out.text));
            if let Some(v) = out.value {
                content.insert("returned".into(), v);
            }
            content.insert("tool_calls".into(), serde_json::json!(out.tool_calls));
            if out.truncated {
                content.insert("truncated".into(), serde_json::Value::Bool(true));
            }
            ToolResult {
                name: call.name.clone(),
                content: serde_json::Value::Object(content),
                is_error: false,
                id: call.id.clone(),
            }
        }
        Err(message) => ToolResult {
            name: call.name.clone(),
            content: serde_json::json!({ "error": message }),
            is_error: true,
            id: call.id.clone(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp_server::tests_support;
    use std::sync::atomic::AtomicUsize;

    struct Echo;
    impl drift_tools::Tool for Echo {
        fn name(&self) -> &str {
            "echo"
        }
        fn description(&self) -> &str {
            "echoes its input"
        }
        fn execute(
            &self,
            input: &serde_json::Value,
            _ctx: &drift_core::SessionContext,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            Ok(serde_json::json!({ "echo": input }))
        }
    }

    struct Fails;
    impl drift_tools::Tool for Fails {
        fn name(&self) -> &str {
            "fails"
        }
        fn description(&self) -> &str {
            "always fails"
        }
        fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &drift_core::SessionContext,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            Err("kaboom".into())
        }
    }

    /// Reads a path; needs `fs:read:<path>` so the ask-mode prompt has something to decide.
    struct Reads;
    impl drift_tools::Tool for Reads {
        fn name(&self) -> &str {
            "reads"
        }
        fn description(&self) -> &str {
            "reads a path"
        }
        fn required_permissions(
            &self,
            input: &serde_json::Value,
            ctx: &drift_core::SessionContext,
        ) -> Vec<drift_core::permissions::Permission> {
            drift_tools::fs_read_perm_for_test(input, "path", ctx)
        }
        fn execute(
            &self,
            input: &serde_json::Value,
            _ctx: &drift_core::SessionContext,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            Ok(serde_json::json!({ "read": input["path"] }))
        }
    }

    struct CountingPrompter {
        decision: drift_tools::PromptDecision,
        asked: Arc<AtomicUsize>,
        paths: Arc<std::sync::Mutex<Vec<String>>>,
    }
    #[async_trait::async_trait]
    impl drift_tools::PermissionPrompter for CountingPrompter {
        async fn ask(
            &self,
            call: &drift_tools::PromptedCall,
            _perm: &drift_core::permissions::Permission,
        ) -> drift_tools::PromptDecision {
            self.asked.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut p) = self.paths.lock() {
                p.push(call.input["path"].as_str().unwrap_or_default().to_string());
            }
            self.decision.clone()
        }
    }

    fn registry() -> Arc<drift_tools::ToolRegistry> {
        let mut r = drift_tools::ToolRegistry::new();
        r.register("echo", Echo);
        r.register("fails", Fails);
        r.register("reads", Reads);
        r.set_permissions(drift_core::permissions::PermissionSet::new());
        Arc::new(r)
    }

    fn context(
        policy: Option<drift_core::WorkerPolicy>,
        ask: Option<AskOwned>,
        bypass: bool,
    ) -> CallContext {
        let mut state = tests_support::state();
        state.tool_registry = registry();
        if let Some(policy) = policy {
            let config = crate::config::DriftConfig {
                worker_policy: Some(Arc::new(policy)),
                ..Default::default()
            };
            state.config = Arc::new(config);
        }
        let spill =
            ToolResultSpill::for_test(std::env::temp_dir().join("drift-code-exec-test"), 16 * 1024);
        CallContext {
            state,
            session_context: drift_core::SessionContext::test(),
            ask,
            bypass,
            spill,
            client_invoker: None,
            sink: None,
            parent_tool_call_id: None,
        }
    }

    fn names() -> Vec<String> {
        vec!["echo".into(), "fails".into(), "reads".into(), "delegate".into(), "code_exec".into()]
    }

    async fn go(ctx: &CallContext, source: &str) -> Result<CodeOutput, String> {
        run(ctx, source, &names()).await
    }

    #[tokio::test]
    async fn a_script_chains_tools_and_returns_only_what_it_prints() {
        let ctx = context(None, None, true);
        let out = go(
            &ctx,
            r#"
            const a = await tools.echo({ n: 1 });
            const b = await tools.echo({ n: a.echo.n + 1 });
            text("saw " + b.echo.n);
            text({ done: true });
            return b.echo.n * 10;
        "#,
        )
        .await
        .unwrap();
        assert_eq!(out.text, "saw 2\n{\"done\":true}");
        assert_eq!(out.value, Some(serde_json::json!(20)));
        assert_eq!(out.tool_calls, 2);
    }

    #[tokio::test]
    async fn only_printed_output_and_the_return_value_come_back() {
        let ctx = context(None, None, true);
        let out = go(&ctx, "const big = await tools.echo({ blob: 'x'.repeat(5000) }); return big.echo.blob.length;")
            .await
            .unwrap();
        assert_eq!(out.text, "", "nothing printed, so nothing but the number comes back");
        assert_eq!(out.value, Some(serde_json::json!(5000)));
    }

    #[tokio::test]
    async fn a_failed_tool_call_throws_and_can_be_caught() {
        let ctx = context(None, None, true);
        let out = go(&ctx, r#"try { await tools.fails({}); text("no"); } catch (e) { text("caught " + e.message); }"#)
            .await
            .unwrap();
        assert!(out.text.starts_with("caught ") && out.text.contains("kaboom"), "{}", out.text);
        let err = go(&ctx, "await tools.fails({});").await.unwrap_err();
        assert!(err.contains("kaboom"), "{err}");
    }

    #[tokio::test]
    async fn the_script_failing_still_reports_what_it_had_printed() {
        let ctx = context(None, None, true);
        let err = go(&ctx, r#"text("before"); await tools.fails({});"#).await.unwrap_err();
        assert!(err.contains("before") && err.contains("kaboom"), "{err}");
    }

    // ---- permissions: a script gets no permission a direct call would not have -------------

    #[tokio::test]
    async fn in_ask_mode_every_inner_call_asks_exactly_as_a_direct_call_does() {
        let asked = Arc::new(AtomicUsize::new(0));
        let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
        let ask = AskOwned {
            prompter: Arc::new(CountingPrompter {
                decision: drift_tools::PromptDecision::AllowOnce,
                asked: asked.clone(),
                paths: paths.clone(),
            }),
            overlay: Arc::new(tokio::sync::Mutex::new(
                drift_tools::SessionPermissionOverlay::default(),
            )),
            plan_mode: false,
        };
        let ctx = context(None, Some(ask), false);
        let out = go(
            &ctx,
            r#"
            const one = await tools.reads({ path: "/p/one.txt" });
            const two = await tools.reads({ path: "/p/two.txt" });
            return [one.read, two.read];
        "#,
        )
        .await
        .unwrap();
        assert_eq!(out.value, Some(serde_json::json!(["/p/one.txt", "/p/two.txt"])));
        assert_eq!(
            asked.load(Ordering::SeqCst),
            2,
            "one prompt per inner call, not one for the script"
        );
        assert_eq!(*paths.lock().unwrap(), vec!["/p/one.txt", "/p/two.txt"]);
    }

    #[tokio::test]
    async fn a_refused_inner_call_throws_inside_the_script_and_nothing_runs() {
        let ask = AskOwned {
            prompter: Arc::new(CountingPrompter {
                decision: drift_tools::PromptDecision::RejectOnce(None),
                asked: Arc::new(AtomicUsize::new(0)),
                paths: Arc::new(std::sync::Mutex::new(Vec::new())),
            }),
            overlay: Arc::new(tokio::sync::Mutex::new(
                drift_tools::SessionPermissionOverlay::default(),
            )),
            plan_mode: false,
        };
        let ctx = context(None, Some(ask), false);
        let out = go(
            &ctx,
            r#"try { await tools.reads({ path: "/secret" }); text("read it"); } catch (e) { text("refused: " + e.message); }"#,
        )
        .await
        .unwrap();
        assert!(out.text.starts_with("refused: "), "{}", out.text);
        assert!(!out.text.contains("read it"));
    }

    #[tokio::test]
    async fn without_a_prompter_a_permission_gap_is_denied_not_granted() {
        let ctx = context(None, None, false);
        let err = go(&ctx, r#"await tools.reads({ path: "/p/a" });"#).await.unwrap_err();
        assert!(
            err.to_lowercase().contains("permission") || err.to_lowercase().contains("denied"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_tool_the_worker_policy_disables_cannot_be_reached_through_a_script() {
        let policy = drift_core::WorkerPolicy {
            disabled_tools: vec!["echo".to_string()],
            ..Default::default()
        };
        let ctx = context(Some(policy), None, true);
        let err = go(&ctx, "await tools.echo({});").await.unwrap_err();
        assert!(err.contains("disabled by the policy"), "{err}");
        // A tool the policy leaves alone still works in the same script context.
        assert!(go(&ctx, "await tools.fails({});").await.unwrap_err().contains("kaboom"));
    }

    #[tokio::test]
    async fn a_script_cannot_start_agents_recurse_or_ask_the_user() {
        let ctx = context(None, None, true);
        for name in ["delegate", "code_exec", "agent", "ask_user"] {
            let err = go(&ctx, &format!("await tools.{name}({{}});")).await.unwrap_err();
            assert!(
                err.contains("is not defined")
                    || err.contains("cannot call")
                    || err.contains("undefined"),
                "{name}: {err}"
            );
        }
        let out = go(&ctx, "return ALL_TOOLS.join(',');").await.unwrap();
        assert_eq!(out.value, Some(serde_json::json!("echo,fails,reads")));
    }

    #[tokio::test]
    async fn a_script_can_only_act_through_tools() {
        let ctx = context(None, None, true);
        for escape in [
            "fs.read('/etc/passwd')",
            "shell.exec('id')",
            "http.get('http://x')",
            "os.exit(1)",
            "process.env",
            "console.log('x')",
        ] {
            let err = go(&ctx, escape).await.unwrap_err();
            assert!(err.contains("not defined"), "{escape}: {err}");
        }
    }

    // ---- limits ------------------------------------------------------------------------------

    #[tokio::test]
    async fn the_tool_call_budget_stops_a_runaway_loop() {
        let ctx = context(None, None, true);
        let err = go(&ctx, "while (true) { await tools.echo({}); }").await.unwrap_err();
        assert!(err.contains(&drift_tools::MAX_TOOL_CALLS.to_string()), "{err}");
    }

    #[tokio::test]
    async fn output_beyond_the_cap_is_cut_and_says_so() {
        let ctx = context(None, None, true);
        let out =
            go(&ctx, "for (let i = 0; i < 40; i++) { text('y'.repeat(1000)); }").await.unwrap();
        assert!(out.truncated);
        assert!(out.text.len() <= drift_tools::MAX_OUTPUT_BYTES + 64, "{} bytes", out.text.len());
        assert!(out.text.ends_with("[output cut: more than 16 KB]"));
    }

    /// The tools the description documents, real ones, over a small tree in `dir`.
    fn real_context(dir: &std::path::Path) -> CallContext {
        let mut ctx = context(None, None, true);
        let mut registry = drift_tools::ToolRegistry::new();
        registry.register("file_glob", drift_tools::FileGlobTool);
        registry.register("file_grep", drift_tools::FileGrepTool);
        registry.register("file_read", drift_tools::FileReadTool);
        registry.register("file_exists", drift_tools::FileExistsTool);
        registry.register("shell_exec", drift_tools::ShellExecTool);
        ctx.state.tool_registry = Arc::new(registry);
        ctx.session_context.cwd = dir.to_path_buf();
        ctx
    }

    fn real_names() -> Vec<String> {
        ["file_glob", "file_grep", "file_read", "file_exists", "shell_exec"]
            .map(String::from)
            .to_vec()
    }

    #[tokio::test]
    async fn the_example_in_the_description_runs_as_written() {
        let description = drift_tools::code_exec_tool_description();
        let example = description
            .split("```")
            .nth(1)
            .expect("the description has a code example")
            .trim_start_matches('\n');
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "// TODO one\n// TODO two\n").unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "fn main() {}\n").unwrap();
        let out = run(&real_context(dir.path()), example, &real_names()).await.unwrap();
        assert!(out.text.contains("a.rs: 2"), "{}", out.text);
        assert!(!out.text.contains("b.rs"), "{}", out.text);
        assert_eq!(out.value, Some(serde_json::json!(1)));
    }

    #[tokio::test]
    async fn the_result_fields_the_description_names_are_what_the_tools_return() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "alpha\nbeta\n").unwrap();
        let script = r#"
            const read = await tools.file_read({ path: "f.txt", start_line: 1, end_line: 2 });
            const glob = await tools.file_glob({ pattern: "*.txt" });
            const grep = await tools.file_grep({ path: "f.txt", pattern: "beta" });
            const sh = await tools.shell_exec({ command: "echo hi" });
            const ex = await tools.file_exists({ path: "f.txt" });
            return {
              read: [read.content, read.total_lines, read.start_line, read.end_line],
              glob: [glob.matches.length, glob.count],
              grep: [grep.total_files, grep.total_matches],
              sh: [sh.stdout.trim(), sh.exit_code],
              ex: [ex.exists, ex.is_file, ex.is_dir],
            };
        "#;
        let out = run(&real_context(dir.path()), script, &real_names()).await.unwrap();
        let v = out.value.unwrap();
        assert_eq!(v["read"][0], "alpha\nbeta");
        assert_eq!(v["read"][1], 2);
        assert_eq!(v["glob"], serde_json::json!([1, 1]));
        assert_eq!(v["grep"], serde_json::json!([1, 1]));
        assert_eq!(v["sh"], serde_json::json!(["hi", 0]));
        assert_eq!(v["ex"], serde_json::json!([true, true, false]));
    }

    /// Scripts a model plausibly writes, each failing in the way its hint addresses. The hint is
    /// checked against the interpreter's real message, so a reworded error shows up here.
    const FAILING_SCRIPTS: &[(&str, &str)] = &[
        ("class A {}", "use plain objects"),
        ("const m = new Map(); return 1;", "plain object as the map"),
        ("const s = new Set(); return 1;", "an array and `includes`"),
        ("return new Date();", "Date.now()"),
        ("console.log('x');", "text(value)"),
        ("return require('fs');", "no module system"),
        ("return fs.readFileSync('a');", "no file system"),
        ("return process.env.HOME;", "no `process`"),
        ("return fetch('http://x');", "no network access"),
        ("const k = 1; k = 2;", "declare it with `let`"),
        ("let a = null; return a.b;", "guard with `?.`"),
        ("return null + 1;", "String(x)"),
        ("const o = {}; return o.nope();", "not a function"),
        ("return [1].nope();", "does not exist here"),
        ("setTimeout(() => 1, 5);", "no timers"),
        ("const o = {a:1}; return [...o];", "Object.assign"),
        ("return 'a' in 5;", "`key in x`"),
        ("function* g(){ yield 1; }", "generators"),
        ("return (x => { await 1; })(1);", "declare it `async`"),
        ("return {a:1} instanceof Foo;", "only `Error`"),
        ("return `unclosed", "check brackets"),
    ];

    #[tokio::test]
    async fn each_known_failure_reaches_the_model_with_a_hint_that_says_what_to_write() {
        let ctx = context(None, None, true);
        let mut missing = Vec::new();
        for (source, expect) in FAILING_SCRIPTS {
            match go(&ctx, source).await {
                Err(e) if e.contains("\nhint: ") && e.contains(expect) => {}
                Err(e) => {
                    missing.push(format!("{source:?}: no hint containing {expect:?} in {e:?}"))
                }
                Ok(out) => missing.push(format!("{source:?}: did not fail: {out:?}")),
            }
        }
        assert!(missing.is_empty(), "\n{}", missing.join("\n"));
    }

    #[tokio::test]
    async fn an_error_the_script_threw_itself_gets_no_hint() {
        let ctx = context(None, None, true);
        let err = go(&ctx, "throw new Error('my own message');").await.unwrap_err();
        assert!(!err.contains("hint:"), "{err}");
    }

    /// One script per language feature the description promises. If the description says it works,
    /// a model will write it; this keeps that sentence honest.
    const PROMISED: &[(&str, &str, &str)] = &[
        ("hoisted function", "return f(2); function f(x) { return x * 2; }", "4"),
        ("for-in", "let k = []; for (const x in {b:1, a:2}) k.push(x); return k.join();", "a,b"),
        ("do/while", "let n = 0; do { n++; } while (false); return n;", "1"),
        (
            "switch",
            "switch (2) { case 1: return 'a'; case 2: return 'b'; default: return 'c'; }",
            "b",
        ),
        (
            "labeled continue",
            "let n = 0; o: for (let i = 0; i < 3; i++) { for (let j = 0; j < 3; j++) { if (j == 1) continue o; n++; } } return n;",
            "3",
        ),
        ("??=", "let a = null; a ??= 5; return a;", "5"),
        ("swap destructuring", "let a = 1, b = 2; [a, b] = [b, a]; return a + ',' + b;", "2,1"),
        (
            "loop-head destructuring",
            "let t = ''; for (const [k, v] of Object.entries({x: 1})) t += k + v; return t;",
            "x1",
        ),
        ("object rest", "const { a, ...r } = { a: 1, b: 2 }; return Object.keys(r).join();", "b"),
        ("in", "return ['a' in { a: 1 }, 'b' in { a: 1 }].join();", "true,false"),
        ("delete", "const o = { a: 1, b: 2 }; delete o.a; return Object.keys(o).join();", "b"),
        (
            "instanceof Error",
            "try { throw new Error('x'); } catch (e) { return e instanceof Error; }",
            "true",
        ),
        ("bitwise", "return (5 & 3) + ',' + (1 << 4) + ',' + (-16 >>> 28);", "1,16,15"),
        ("Array.from", "return Array.from({ length: 3 }, (_, i) => i).join();", "0,1,2"),
        (
            "Object.fromEntries",
            "return JSON.stringify(Object.fromEntries([['a', 1]]));",
            r#"{"a":1}"#,
        ),
        ("Date.now", "return typeof Date.now();", "number"),
        ("new Array", "return new Array(2).fill(1).join();", "1,1"),
        (
            "array entries",
            "let t = ''; for (const [i, v] of ['a'].entries()) t += i + v; return t;",
            "0a",
        ),
        ("string spread", "return [...'ab'].length;", "2"),
    ];

    #[tokio::test]
    async fn every_language_feature_the_description_promises_works() {
        let ctx = context(None, None, true);
        let mut wrong = Vec::new();
        for (what, source, expected) in PROMISED {
            match go(&ctx, source).await {
                Ok(out) => {
                    let got = match out.value {
                        Some(serde_json::Value::String(s)) => s,
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    if got != *expected {
                        wrong.push(format!("{what}: expected {expected:?}, got {got:?}"));
                    }
                }
                Err(e) => wrong.push(format!("{what}: failed: {e}")),
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// A context wired to a notification channel and a script call id, as a live turn has.
    type Notifications = tokio::sync::mpsc::UnboundedReceiver<
        agent_client_protocol::schema::v1::SessionNotification,
    >;
    type Keepalive =
        tokio::sync::mpsc::UnboundedSender<agent_client_protocol::schema::v1::SessionNotification>;

    /// The strong sender is returned too: the turn owns it for as long as it runs, and the script
    /// context only borrows it weakly, so a test has to hold it the same way.
    fn reporting_context() -> (CallContext, Notifications, Keepalive) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut ctx = context(None, None, true);
        ctx.sink = Some(tx.downgrade());
        ctx.parent_tool_call_id = Some("script-1".to_string());
        (ctx, rx, tx)
    }

    fn drain(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<
            agent_client_protocol::schema::v1::SessionNotification,
        >,
    ) -> Vec<serde_json::Value> {
        let mut out = Vec::new();
        while let Ok(n) = rx.try_recv() {
            out.push(serde_json::to_value(n.update).unwrap());
        }
        out
    }

    #[tokio::test]
    async fn every_inner_call_is_announced_started_then_finished_under_the_script() {
        let (ctx, mut rx, _turn) = reporting_context();
        go(&ctx, "await tools.echo({ n: 1 }); await tools.echo({ n: 2 });").await.unwrap();
        let updates = drain(&mut rx);
        let shape: Vec<_> = updates
            .iter()
            .map(|u| {
                format!(
                    "{}:{}",
                    u["sessionUpdate"].as_str().unwrap(),
                    u["toolCallId"].as_str().unwrap()
                )
            })
            .collect();
        assert_eq!(
            shape,
            [
                "tool_call:script-1.1",
                "tool_call_update:script-1.1",
                "tool_call:script-1.2",
                "tool_call_update:script-1.2"
            ]
        );
        assert!(updates.iter().all(|u| u["_meta"]["parentToolCallId"] == "script-1"));
        assert!(updates.iter().all(|u| u["_meta"]["toolName"] == "echo"));
    }

    #[tokio::test]
    async fn a_failed_inner_call_is_announced_failed() {
        let (ctx, mut rx, _turn) = reporting_context();
        go(&ctx, "try { await tools.fails({}); } catch (e) {}").await.unwrap();
        let updates = drain(&mut rx);
        let done = updates.iter().find(|u| u["sessionUpdate"] == "tool_call_update").unwrap();
        assert_eq!(done["status"], "failed");
    }

    #[tokio::test]
    async fn a_call_the_policy_refuses_is_still_announced_and_finishes_failed() {
        let policy =
            drift_core::WorkerPolicy { disabled_tools: vec!["echo".into()], ..Default::default() };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut ctx = context(Some(policy), None, true);
        ctx.sink = Some(tx.downgrade());
        let _turn = tx;
        ctx.parent_tool_call_id = Some("script-2".to_string());
        go(&ctx, "try { await tools.echo({}); } catch (e) {}").await.unwrap();
        let updates = drain(&mut rx);
        assert_eq!(updates.len(), 2, "{updates:#?}");
        assert_eq!(updates[1]["status"], "failed");
    }

    #[tokio::test]
    async fn without_a_connection_nothing_is_announced_and_the_script_still_runs() {
        let ctx = context(None, None, true);
        let out = go(&ctx, "const r = await tools.echo({ n: 5 }); return r.echo.n;").await.unwrap();
        assert_eq!(out.value, Some(serde_json::json!(5)));
    }

    #[tokio::test]
    async fn without_a_script_call_id_inner_calls_carry_no_parent_and_no_derived_id() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut ctx = context(None, None, true);
        ctx.sink = Some(tx.downgrade());
        let _turn = tx;
        go(&ctx, "await tools.echo({});").await.unwrap();
        let updates = drain(&mut rx);
        assert!(
            updates.iter().all(|u| u["_meta"].get("parentToolCallId").is_none()),
            "{updates:#?}"
        );
    }

    #[test]
    fn a_failed_call_keeps_no_change_and_a_successful_one_keeps_its_own() {
        let change = drift_tools::ChangeReport::Text {
            path: std::path::PathBuf::from("/p/f"),
            old: None,
            new: "x".into(),
        };
        let result = |is_error| ToolResult {
            name: "file_write".into(),
            content: serde_json::json!({}),
            is_error,
            id: Some("s.1".into()),
        };
        assert!(persistable_change(&result(true), Some(&change)).is_none());
        assert_eq!(persistable_change(&result(false), Some(&change)), Some(&change));
        assert!(persistable_change(&result(false), None).is_none());
    }

    #[tokio::test]
    async fn a_finished_script_does_not_keep_the_turns_notification_channel_open() {
        // A function a script declares closes over its scope, which holds the context: a cycle that
        // is never freed. The turn waits for its notification channel to close before it answers
        // the prompt, so the context must not be what keeps that channel open.
        let (mut ctx, mut rx, turn) = reporting_context();
        ctx.parent_tool_call_id = Some("script-9".to_string());
        go(&ctx, "function f() { return 1; } const g = () => f; return g()();").await.unwrap();
        drop(turn); // the turn ends and lets go of its sender
        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            while rx.recv().await.is_some() {}
        })
        .await;
        assert!(closed.is_ok(), "the channel must close once the turn drops its sender");
        // And a call made after that is simply not announced, rather than failing.
        let after = ctx.call_tool("echo", serde_json::json!({}), 1).await;
        assert!(!after.is_error);
    }

    #[tokio::test]
    async fn a_script_stops_at_the_time_limit_it_is_given_and_says_how_long_that_was() {
        let ctx = context(None, None, true);
        // A loop that makes no tool call, so only the time limit can end it.
        let began = Instant::now();
        let err = run_within(&ctx, "while (true) { }", &names(), Duration::from_secs(1), None)
            .await
            .unwrap_err();
        assert!(began.elapsed() < Duration::from_secs(4), "{:?}", began.elapsed());
        assert!(err.contains("stopped after 1 seconds"), "{err}");
        let err = run_within(&ctx, "while (true) { }", &names(), Duration::from_secs(2), None)
            .await
            .unwrap_err();
        assert!(err.contains("stopped after 2 seconds"), "names the limit it was given: {err}");
    }

    #[test]
    fn the_time_a_call_may_take_is_its_timeout_secs_but_a_foreground_call_never_exceeds_the_default()
     {
        let default = Duration::from_secs(drift_tools::MAX_SECONDS);
        assert_eq!(foreground_budget(&serde_json::json!({})), default);
        assert_eq!(
            foreground_budget(&serde_json::json!({"timeout_secs": 5})),
            Duration::from_secs(5),
            "shorter is honoured"
        );
        assert_eq!(
            foreground_budget(&serde_json::json!({"timeout_secs": 600})),
            default,
            "longer is not"
        );
        assert_eq!(foreground_budget(&serde_json::json!({"timeout_secs": 0})), default);
        assert_eq!(foreground_budget(&serde_json::json!({"timeout_secs": "9"})), default);
    }

    #[tokio::test]
    async fn a_parameter_that_is_not_one_object_is_explained() {
        let ctx = context(None, None, true);
        let err = go(&ctx, r#"await tools.echo("just a string");"#).await.unwrap_err();
        assert!(err.contains("ONE object"), "{err}");
    }

    #[tokio::test]
    async fn a_script_that_does_not_parse_says_so_without_running() {
        let ctx = context(None, None, true);
        let err = go(&ctx, "let = ;").await.unwrap_err();
        assert!(err.contains("could not parse"), "{err}");
    }

    #[tokio::test]
    async fn an_oversized_tool_result_inside_a_script_is_spilled_to_a_file_not_inlined() {
        let dir = tempfile::tempdir().unwrap();
        let mut ctx = context(None, None, true);
        ctx.spill = ToolResultSpill::for_test(dir.path().to_path_buf(), 256);
        let out = go(&ctx, "const r = await tools.echo({ blob: 'z'.repeat(4000) }); return r;")
            .await
            .unwrap();
        let returned = out.value.expect("the spill pointer is what the script got").to_string();
        assert!(returned.contains("Tool output too large"), "{returned}");
        assert!(
            returned.len() < 600,
            "the 4000-byte payload must not be inlined: {} bytes",
            returned.len()
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "the full result is on disk");
    }

    /// Counts how many times it ran; each run takes a moment so a stop can land between two.
    struct Tick(Arc<AtomicUsize>);
    impl drift_tools::Tool for Tick {
        fn name(&self) -> &str {
            "tick"
        }
        fn description(&self) -> &str {
            "counts"
        }
        fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &drift_core::SessionContext,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(5));
            Ok(serde_json::json!({}))
        }
    }

    fn ticking_context() -> (CallContext, Arc<AtomicUsize>) {
        let ticks = Arc::new(AtomicUsize::new(0));
        let mut ctx = context(None, None, true);
        let mut registry = drift_tools::ToolRegistry::new();
        registry.register("tick", Tick(ticks.clone()));
        ctx.state.tool_registry = Arc::new(registry);
        (ctx, ticks)
    }

    /// Blocks until told its call was abandoned; records whether it was.
    struct WaitsForStop {
        saw_stop: Arc<std::sync::atomic::AtomicBool>,
        finished: Arc<std::sync::atomic::AtomicBool>,
    }
    impl drift_tools::Tool for WaitsForStop {
        fn name(&self) -> &str {
            "waits"
        }
        fn description(&self) -> &str {
            "waits"
        }
        fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &drift_core::SessionContext,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            for _ in 0..300 {
                if drift_tools::cancel::is_cancelled() {
                    self.saw_stop.store(true, Ordering::SeqCst);
                    return Err("stopped".into());
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            self.finished.store(true, Ordering::SeqCst);
            Ok(serde_json::json!({}))
        }
    }

    #[tokio::test]
    async fn a_call_still_running_when_the_script_ends_is_told_to_stop() {
        let saw = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut ctx = context(None, None, true);
        let mut registry = drift_tools::ToolRegistry::new();
        registry
            .register("waits", WaitsForStop { saw_stop: saw.clone(), finished: finished.clone() });
        registry.register("tick", Tick(Arc::new(AtomicUsize::new(0))));
        ctx.state.tool_registry = Arc::new(registry);
        // The background call has started (the script yields through `tick` calls first) and is
        // still in flight when the script returns.
        let names = vec!["waits".to_string(), "tick".to_string()];
        let script = "async function bg() { await tools.waits({}); } bg();
             for (let i = 0; i < 40; i++) { await tools.tick({}); }
             return 1;";
        run(&ctx, script, &names).await.unwrap();
        for _ in 0..100 {
            if saw.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(saw.load(Ordering::SeqCst), "the running call was told to stop");
        assert!(!finished.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn dropping_a_running_script_stops_the_tool_calls_it_was_making() {
        // This is what `session/cancel` does: the turn future, and with it the script, is dropped.
        let (ctx, ticks) = ticking_context();
        let names = vec!["tick".to_string()];
        let script = run(&ctx, "while (true) { await tools.tick({}); }", &names);
        let _ = tokio::time::timeout(Duration::from_millis(150), script).await;
        let at_drop = ticks.load(Ordering::SeqCst);
        assert!(at_drop > 0, "the script was running");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(
            ticks.load(Ordering::SeqCst),
            at_drop,
            "no tool call after the script was dropped"
        );
    }

    #[tokio::test]
    async fn a_task_an_async_function_started_cannot_keep_calling_tools_after_the_script_ends() {
        let (ctx, ticks) = ticking_context();
        let names = vec!["tick".to_string()];
        // The script returns immediately; the async function it started would loop on its own.
        let out = run(
            &ctx,
            "async function spin() { while (true) { await tools.tick({}); } } spin(); return 1;",
            &names,
        )
        .await
        .unwrap();
        assert_eq!(out.value, Some(serde_json::json!(1)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let after_end = ticks.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(ticks.load(Ordering::SeqCst), after_end, "the leftover task made no more calls");
    }

    #[tokio::test]
    async fn a_script_that_times_out_leaves_nothing_running() {
        let (ctx, ticks) = ticking_context();
        let names = vec!["tick".to_string()];
        // A script that never ends, abandoned by an outer timeout shorter than the script's own.
        let _ = tokio::time::timeout(
            Duration::from_millis(120),
            run(&ctx, "async function a() { while (true) { await tools.tick({}); } } a(); while (true) { await tools.tick({}); }", &names),
        )
        .await;
        let at_stop = ticks.load(Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(ticks.load(Ordering::SeqCst), at_stop);
    }

    #[tokio::test]
    async fn the_result_the_model_sees_names_output_return_value_and_call_count() {
        let call = ToolCall {
            name: "code_exec".into(),
            arguments: serde_json::json!({}),
            id: Some("c".into()),
        };
        let ok = into_result(
            &call,
            Ok(CodeOutput {
                text: "hi".into(),
                value: Some(serde_json::json!(3)),
                tool_calls: 2,
                truncated: false,
            }),
        );
        assert_eq!(ok.content, serde_json::json!({"output": "hi", "returned": 3, "tool_calls": 2}));
        assert!(!ok.is_error);
        let bad = into_result(&call, Err("boom".into()));
        assert!(bad.is_error);
        assert_eq!(bad.content, serde_json::json!({"error": "boom"}));
    }
}
