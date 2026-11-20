//! Drift Script execution tool for the Drift AI agent.
//!
//! Enables the LLM to execute inline Drift Script code as a tool call,
//! with access to the full B1 stdlib (fs, shell, http, log, console).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::{Tool, ToolError};
use drift_core::SessionContext;
use drift_core::permissions::Permission;

/// How long a script may run when the call names no `timeout_secs`.
pub const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Executes an inline Drift Script and returns the result.
///
/// The script runs on the calling (blocking) thread, in a runtime of its own. That thread cannot be
/// killed from outside, so it is told to stop instead: the interpreter's stop flag is raised when the
/// call is abandoned (the turn was cancelled, or the executor gave up on it) or when the time limit
/// passes, and the interpreter checks it at every loop pass and call, and `shell.exec` kills the
/// command it is waiting on.
pub struct ScriptExecTool;

impl Tool for ScriptExecTool {
    fn name(&self) -> &str {
        "script_exec"
    }

    fn description(&self) -> &str {
        "Executes an inline Drift Script and returns the result. \
         The script runs with access to the B1 standard library (fs, shell, http, log, console). \
         Use this for complex multi-step operations, conditional logic, or data processing."
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "source": {
                    "type": "string",
                    "description": "Drift Script source code to execute"
                }
            },
            "required": ["source"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn required_permissions(
        &self,
        _input: &serde_json::Value,
        _ctx: &SessionContext,
    ) -> Vec<Permission> {
        vec![Permission::ShellExec("drift_script_exec".to_string())]
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let source = input["source"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'source' field".into()))?;

        if source.trim().is_empty() {
            return Err(Box::new(ToolError::InvalidInput("source must not be empty".into())));
        }

        // The flag the executor raises when it abandons this call, read once here because the
        // watcher below runs on another thread, which has no scope of its own.
        let cancel_flag = crate::cancel::current();
        let timeout = Duration::from_secs(
            input["timeout_secs"].as_u64().filter(|&s| s > 0).unwrap_or(DEFAULT_TIMEOUT_SECS),
        );

        let rt = tokio::runtime::Runtime::new()
            .map_err(|e| ToolError::ExecutionError(format!("failed to create runtime: {}", e)))?;

        rt.block_on(async {
            let stmts = drift_script::ScriptParser::new()
                .parse(source)
                .map_err(|e| ToolError::InvalidInput(format!("parse error: {}", e)))?;

            let env = std::sync::Arc::new(drift_script::Environment::new());
            let stop = env.stop_handle();
            let mut interpreter = drift_script::Interpreter::with_env(env)
                .with_source(Some(std::sync::Arc::new(source.to_string())));
            // `embedded()` (not `new()`): the script runs inside the agent's
            // own process, so `os.exit` must error instead of exiting.
            drift_script_stdlib::BindingRegistry::embedded().register_to(&interpreter);

            // Raised from outside the interpreter's own future: by the watcher below when the call
            // is abandoned or the time is up. The interpreter and `shell.exec` both read it.
            let ended = std::sync::Arc::new(AtomicBool::new(false));
            let watcher = {
                let (stop, ended, cancel_flag) = (stop.clone(), ended.clone(), cancel_flag.clone());
                std::thread::spawn(move || {
                    let deadline = Instant::now() + timeout;
                    while !ended.load(Ordering::SeqCst) {
                        if crate::cancel::is_cancelled_flag(&cancel_flag)
                            || Instant::now() >= deadline
                        {
                            stop.store(true, Ordering::SeqCst);
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(20));
                    }
                })
            };

            let result = interpreter.evaluate(&stmts).await;
            ended.store(true, Ordering::SeqCst);
            let _ = watcher.join();

            // Whether the stop was raised by this tool (the call was abandoned or the time ran out),
            // read after the watcher is done. A script can end "normally" under a stop: killing the
            // command `shell.exec` was waiting on makes it return, and if that was the last
            // statement nothing else notices. The model must still be told it was cut short.
            let was_stopped = stop.load(Ordering::SeqCst);
            match result {
                Err(drift_script::RuntimeError::Stopped) => {
                    Err(stopped_error(&cancel_flag, timeout))
                }
                Ok(_) if was_stopped => Err(stopped_error(&cancel_flag, timeout)),
                Ok(_) => Ok::<_, Box<dyn std::error::Error + Send + Sync>>(
                    serde_json::json!({"executed": true}),
                ),
                Err(e) => Err(Box::new(ToolError::ExecutionError(format!(
                    "script execution error: {}",
                    e
                ))) as Box<dyn std::error::Error + Send + Sync>),
            }
        })
    }
}

fn stopped_error(
    cancel: &Option<std::sync::Arc<AtomicBool>>,
    timeout: Duration,
) -> Box<dyn std::error::Error + Send + Sync> {
    Box::new(ToolError::ExecutionError(stopped_message(cancel, timeout)))
}

/// Why a stopped script stopped, for the error the model reads.
fn stopped_message(cancel: &Option<std::sync::Arc<AtomicBool>>, timeout: Duration) -> String {
    if crate::cancel::is_cancelled_flag(cancel) {
        "script stopped: the call was cancelled".to_string()
    } else {
        format!("script stopped: it ran longer than {} seconds", timeout.as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    /// Runs `source` the way the executor does: on a blocking thread, with a cancel flag the
    /// executor raises when it abandons the call. Returns the flag and the thread's result channel.
    fn run_abandonable(
        source: &str,
    ) -> (Arc<AtomicBool>, std::sync::mpsc::Receiver<Result<serde_json::Value, String>>) {
        let flag = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let (f, src) = (flag.clone(), source.to_string());
        std::thread::spawn(move || {
            let _scope = crate::cancel::enter(f);
            let input = serde_json::json!({ "source": src });
            let out =
                ScriptExecTool.execute(&input, &SessionContext::test()).map_err(|e| e.to_string());
            let _ = tx.send(out);
        });
        (flag, rx)
    }

    #[test]
    fn a_script_that_never_ends_stops_when_the_call_is_abandoned() {
        let (flag, rx) = run_abandonable("let i = 0; while (true) { i = i + 1; }");
        std::thread::sleep(Duration::from_millis(300));
        assert!(rx.try_recv().is_err(), "it is still running before the cancel");
        flag.store(true, Ordering::SeqCst);
        let out = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the thread must stop, not spin forever");
        assert!(out.is_err(), "a stopped script is an error, not a success: {out:?}");
    }

    #[test]
    fn a_script_waiting_on_a_command_kills_it_when_the_call_is_abandoned() {
        let dir = std::env::temp_dir().join(format!("drift-script-kill-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("late");
        let _ = std::fs::remove_file(&marker);
        let src = format!("shell.exec(\"sleep 3; touch {}\");", marker.display());
        let (flag, rx) = run_abandonable(&src);
        std::thread::sleep(Duration::from_millis(500));
        flag.store(true, Ordering::SeqCst);
        let started = Instant::now();
        let returned = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the script returns promptly once abandoned");
        assert!(returned.is_err(), "an abandoned script is an error, not a success: {returned:?}");
        assert!(started.elapsed() < Duration::from_secs(2), "it did not wait out the command");
        std::thread::sleep(Duration::from_millis(3500));
        assert!(!marker.exists(), "the command finished its work after the call was abandoned");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_script_that_finishes_normally_is_unaffected_by_the_cancel_machinery() {
        let (_flag, rx) = run_abandonable("let n = 0; for (let i = 0; i < 1000; i++) { n += i; }");
        let out = rx.recv_timeout(Duration::from_secs(5)).unwrap().expect("runs to completion");
        assert_eq!(out, serde_json::json!({"executed": true}));
    }

    #[test]
    fn with_no_cancel_scope_at_all_a_script_still_runs() {
        let input = serde_json::json!({ "source": "let x = 1 + 1;" });
        assert!(ScriptExecTool.execute(&input, &SessionContext::test()).is_ok());
    }

    #[test]
    fn a_script_that_runs_past_its_time_limit_is_stopped_and_says_why() {
        // On its own thread with a hard wait, so a broken limit fails this test instead of hanging
        // it (the script is an endless loop).
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let input = serde_json::json!({ "source": "while (true) { }", "timeout_secs": 1 });
            let out =
                ScriptExecTool.execute(&input, &SessionContext::test()).map_err(|e| e.to_string());
            let _ = tx.send(out);
        });
        let started = Instant::now();
        let out = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the time limit must end an endless script");
        let err = out.expect_err("a script that never ends must not succeed");
        assert!(started.elapsed() < Duration::from_secs(4), "{:?}", started.elapsed());
        assert!(err.contains("longer than 1 seconds"), "the reason is the time limit: {err}");
    }

    #[test]
    fn a_script_stopped_while_a_command_runs_reports_the_stop_not_success() {
        // The command is killed by the stop, so `shell.exec` comes back at once with an error
        // value; the script then has nothing left to do. It must still report that it was stopped,
        // not that it executed: the model reads this result.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let input =
                serde_json::json!({ "source": "shell.exec(\"sleep 5\");", "timeout_secs": 1 });
            let out =
                ScriptExecTool.execute(&input, &SessionContext::test()).map_err(|e| e.to_string());
            let _ = tx.send(out);
        });
        let out = rx.recv_timeout(Duration::from_secs(5)).expect("returns once the limit passes");
        let err = out.expect_err("a script cut short by its time limit is not a success");
        assert!(err.contains("longer than 1 seconds"), "{err}");
    }

    #[test]
    fn a_cancelled_script_says_it_was_cancelled_not_that_it_timed_out() {
        let (flag, rx) = run_abandonable("while (true) { }");
        std::thread::sleep(Duration::from_millis(200));
        flag.store(true, Ordering::SeqCst);
        let err = rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap_err();
        assert!(err.contains("cancelled"), "{err}");
        assert!(!err.contains("longer than"), "{err}");
    }

    #[test]
    fn a_zero_or_missing_timeout_means_the_default_not_no_limit() {
        // Several short loops with a pause between them: a zero-second limit would stop the script
        // at its first loop pass, where the default lets it finish. Each value must give the default.
        let source = "for (let i = 0; i < 4; i++) { shell.exec(\"sleep 0.15\"); }";
        for t in [serde_json::json!(0), serde_json::Value::Null, serde_json::json!("x")] {
            let input = serde_json::json!({ "source": source, "timeout_secs": t });
            let out = ScriptExecTool.execute(&input, &SessionContext::test());
            assert!(
                out.is_ok(),
                "timeout_secs {t} must mean the default, not a zero limit: {out:?}"
            );
        }
        assert_eq!(DEFAULT_TIMEOUT_SECS, 120);
    }

    #[test]
    fn the_tool_advertises_timeout_secs_with_its_default() {
        let schema = ScriptExecTool.schema_with_timeout();
        let t = &schema.as_object().unwrap()["properties"]["timeout_secs"];
        assert_eq!(t["type"], "integer", "{schema:?}");
    }

    #[test]
    fn test_script_exec_name() {
        assert_eq!(ScriptExecTool.name(), "script_exec");
    }

    #[test]
    fn test_script_exec_simple_expression() {
        let input = serde_json::json!({
            "source": "console.log(\"hello from script\");"
        });
        let result = ScriptExecTool.execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(result["executed"], true);
    }

    #[test]
    fn test_script_exec_multiple_statements() {
        let input = serde_json::json!({
            "source": "let x = 1 + 2;\nconsole.log(x);"
        });
        let result = ScriptExecTool.execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(result["executed"], true);
    }

    #[test]
    fn test_script_exec_missing_source() {
        let input = serde_json::json!({});
        let result = ScriptExecTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_script_exec_empty_source() {
        let input = serde_json::json!({"source": "   "});
        let result = ScriptExecTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_script_exec_syntax_error() {
        let input = serde_json::json!({
            "source": "let x = ;"
        });
        let result = ScriptExecTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_script_exec_requires_shell_permission() {
        let perms = ScriptExecTool
            .required_permissions(&serde_json::json!({"source": "1;"}), &SessionContext::test());
        assert_eq!(perms.len(), 1);
        match &perms[0] {
            Permission::ShellExec(s) => assert_eq!(s, "drift_script_exec"),
            other => panic!("expected ShellExec, got {:?}", other),
        }
    }

    #[test]
    fn test_script_exec_os_exit_does_not_kill_process() {
        // `os.exit` from an LLM-supplied script must not terminate the agent
        // process: if this regresses, the test binary exits here and the
        // whole test run dies rather than a single assertion failing.
        let input = serde_json::json!({
            "source": "os.exit(0);\nconsole.log(\"still alive\");"
        });
        let result = ScriptExecTool.execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(result["executed"], true);
    }

    #[test]
    fn test_script_exec_fs_read() {
        let input = serde_json::json!({
            "source": r#"console.log(fs.read("Cargo.toml"));"#
        });
        let result = ScriptExecTool.execute(&input, &SessionContext::test()).unwrap();
        assert_eq!(result["executed"], true);
    }
}
