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

use drift_provider::{ToolCall, ToolResult};
use drift_script::{DriftValue, Interpreter, NativeFn, ScriptParser, THROW_KEY};
use drift_script_stdlib::BindingRegistry;

use crate::acp_server::{AcpServer, AskResolution, ServerState, ToolResultSpill};

/// Tools a script may not call: itself (runaway recursion) and the ones that start other agents or
/// talk to the user, which a script has no business doing unattended.
const NOT_CALLABLE: &[&str] = &["code_exec", "agent", "delegate", "delegation_check", "ask_user"];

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
    /// Runs one tool call exactly as the turn loop would: policy first, then the shared execution
    /// path with the turn's own approval, hook and bypass settings.
    async fn call_tool(&self, name: &str, arguments: serde_json::Value) -> ToolResult {
        let call = ToolCall { name: name.to_string(), arguments, id: None };
        if let Some(refusal) = AcpServer::policy_refusal(&self.state, name) {
            return ToolResult {
                name: call.name,
                content: serde_json::json!({ "error": refusal }),
                is_error: true,
                id: None,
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
            std::slice::from_ref(&call),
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
            name: call.name,
            content: serde_json::json!({ "error": "the tool produced no result" }),
            is_error: true,
            id: None,
        })
    }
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
                if calls.fetch_add(1, Ordering::SeqCst) >= drift_tools::MAX_TOOL_CALLS {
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
                    result = ctx.call_tool(&tool, arguments) => result,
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

/// Runs `source` and returns what it printed and returned. Never panics and never runs past the
/// time budget: a script that loops forever is stopped by the deadline.
pub(crate) async fn run(
    ctx: &CallContext,
    source: &str,
    tool_names: &[String],
) -> Result<CodeOutput, String> {
    let stmts = ScriptParser::allowing_top_level_return()
        .parse(source)
        .map_err(|e| format!("could not parse the script: {e}"))?;

    let printed = Arc::new(std::sync::Mutex::new(Printed::default()));
    let calls = Arc::new(AtomicUsize::new(0));
    let started = Instant::now();
    let budget = Duration::from_secs(drift_tools::MAX_SECONDS);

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
        let sink = sink.clone();
        Box::pin(async move {
            let piece = args.first().map(display).unwrap_or_default();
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
            drift_tools::MAX_SECONDS
        )),
        Ok(Err(e)) => Err(describe_failure(&e, &text)),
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
