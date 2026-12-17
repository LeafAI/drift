//! Shell execution tool for the Drift AI agent.

use crate::{Tool, ToolError, resolve_path};
use drift_core::SessionContext;
use drift_core::permissions::Permission;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Default wall-clock timeout for a shell command, in seconds.
const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Executes a shell command and returns stdout, stderr, and exit code.
pub struct ShellExecTool;

impl Tool for ShellExecTool {
    fn name(&self) -> &str {
        "shell_exec"
    }

    fn description(&self) -> &str {
        "Executes a shell command and returns stdout, stderr, and exit code."
    }

    fn required_permissions(
        &self,
        input: &serde_json::Value,
        _ctx: &SessionContext,
    ) -> Vec<Permission> {
        match input.get("command").and_then(|v| v.as_str()) {
            Some(cmd) => vec![Permission::ShellExec(cmd.to_string())],
            None => Vec::new(),
        }
    }

    fn parameters_schema(&self) -> schemars::Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell command to execute"
                },
                "cwd": {
                    "type": "string",
                    "description": "Optional working directory for the command"
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "description": "Optional wall-clock timeout in seconds (default 120). The command is killed if it exceeds this."
                }
            },
            "required": ["command"],
            "additionalProperties": false
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let command = input["command"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'command' field".into()))?;

        if command.trim().is_empty() {
            return Err(Box::new(ToolError::InvalidInput("command must not be empty".into())));
        }

        let timeout = Duration::from_secs(
            input["timeout_secs"].as_u64().filter(|&s| s > 0).unwrap_or(DEFAULT_TIMEOUT_SECS),
        );

        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(command)
            // Explicitly close stdin rather than letting it default to
            // inherit. drift's own ACP transport reads JSON-RPC from its
            // stdin; if the child (or a subprocess it spawns, e.g. a test
            // runner that probes/reads stdin) inherited that same fd, it
            // would race drift's own stdin reader for bytes off the same
            // pipe, corrupting the JSON-RPC stream and killing the whole
            // session. No shell command drift runs needs interactive input.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(ref path) = ctx.path_override {
            cmd.env("PATH", path);
        }
        if let Some(cwd) = input["cwd"].as_str() {
            // An explicit "cwd" input is user/model intent: resolve it
            // against the session's own cwd (never the process cwd) and set
            // it as-is, even if invalid -- an invalid explicit cwd should
            // surface as a command spawn error, not be silently ignored.
            cmd.current_dir(resolve_path(ctx, cwd));
        } else if ctx.cwd.is_dir() {
            cmd.current_dir(&ctx.cwd);
        } else {
            // The session's own cwd was deleted, moved, or never existed, so
            // the child `sh` would inherit it and fail at init with a getcwd
            // error. Fall back to a directory that exists so the command
            // runs cleanly.
            let fallback = dirs::home_dir()
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| std::path::PathBuf::from("/"));
            cmd.current_dir(fallback);
        }
        // Put the child in its own process group so a timeout can signal the
        // whole group (the command plus any subprocesses it spawned).
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| ToolError::ExecutionError(format!("failed to execute command: {}", e)))?;

        // Drain stdout/stderr on dedicated threads so a large output stream can
        // never deadlock the child against a full pipe buffer.
        let mut stdout_pipe = child.stdout.take();
        let mut stderr_pipe = child.stderr.take();
        let out_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = stdout_pipe.as_mut() {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });
        let err_handle = thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = stderr_pipe.as_mut() {
                let _ = pipe.read_to_end(&mut buf);
            }
            buf
        });

        let deadline = Instant::now() + timeout;
        let status = loop {
            match child.try_wait().map_err(|e| {
                ToolError::ExecutionError(format!("failed to wait on command: {}", e))
            })? {
                Some(status) => break status,
                None => {
                    // The call was abandoned (the turn was cancelled, or the executor gave up on
                    // it): stop the command, and its subprocesses, rather than let it finish.
                    if crate::cancel::is_cancelled() {
                        kill_child(&mut child);
                        let _ = child.wait();
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                        return Err(Box::new(ToolError::ExecutionError(
                            "command cancelled".to_string(),
                        )));
                    }
                    if Instant::now() >= deadline {
                        kill_child(&mut child);
                        let _ = child.wait();
                        let _ = out_handle.join();
                        let _ = err_handle.join();
                        return Err(Box::new(ToolError::ExecutionError(format!(
                            "command timed out after {}s",
                            timeout.as_secs()
                        ))));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        };

        let stdout = out_handle.join().unwrap_or_default();
        let stderr = err_handle.join().unwrap_or_default();

        Ok(serde_json::json!({
            "stdout": String::from_utf8_lossy(&stdout).to_string(),
            "stderr": String::from_utf8_lossy(&stderr).to_string(),
            "exit_code": status.code()
        }))
    }
}

/// Kills a timed-out child. On Unix, signals the child's whole process group
/// (negative PID) so subprocesses are torn down too, falling back to killing the
/// direct child. On other platforms, kills just the child.
fn kill_child(child: &mut Child) {
    #[cfg(unix)]
    {
        // The child is its own process-group leader, so pgid == child pid.
        let pid = child.id() as i32;
        let killed_group = Command::new("kill")
            .arg("-KILL")
            .arg(format!("-{}", pid))
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !killed_group {
            let _ = child.kill();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = child.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shell_exec_name() {
        assert_eq!(ShellExecTool.name(), "shell_exec");
    }

    #[test]
    fn test_shell_exec_echo() {
        let input = serde_json::json!({"command": "echo hello"});
        let result = ShellExecTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["exit_code"].as_i64().unwrap(), 0);
        assert!(result["stdout"].as_str().unwrap().contains("hello"));
    }

    #[test]
    fn test_shell_exec_no_cwd_input_runs_in_session_cwd() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker.txt"), "").unwrap();
        let ctx = SessionContext {
            session_id: drift_core::SessionId("test-session".to_string()),
            session_dir: dir.path().to_path_buf(),
            cwd: dir.path().to_path_buf(),
            session_manager: None,
            path_override: None,
        };

        // No explicit "cwd" input: must run in the session's own cwd, not
        // the agent process's std::env::current_dir().
        let input = serde_json::json!({"command": "ls marker.txt"});
        let result = ShellExecTool.execute(&input, &ctx).unwrap();

        assert_eq!(
            result["exit_code"].as_i64().unwrap(),
            0,
            "command must run in the session's own cwd where marker.txt exists: {result:?}"
        );
    }

    #[test]
    fn test_shell_exec_missing_command() {
        let input = serde_json::json!({});
        let result = ShellExecTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_shell_exec_empty_command() {
        let input = serde_json::json!({"command": "   "});
        let result = ShellExecTool.execute(&input, &SessionContext::test());
        assert!(result.is_err());
    }

    #[test]
    fn test_shell_exec_failing_command() {
        let input = serde_json::json!({"command": "exit 1"});
        let result = ShellExecTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["exit_code"].as_i64().unwrap(), 1);
    }

    #[test]
    fn test_shell_exec_stderr() {
        let input = serde_json::json!({"command": "echo error >&2"});
        let result = ShellExecTool.execute(&input, &SessionContext::test()).unwrap();

        assert!(result["stderr"].as_str().unwrap().contains("error"));
    }

    #[test]
    fn test_shell_exec_times_out() {
        let input = serde_json::json!({"command": "sleep 10", "timeout_secs": 1});
        let start = std::time::Instant::now();
        let result = ShellExecTool.execute(&input, &SessionContext::test());

        assert!(result.is_err(), "expected timeout error");
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert!(start.elapsed().as_secs() < 5, "should kill promptly, not wait 10s");
    }

    #[test]
    fn test_shell_exec_completes_within_timeout() {
        let input = serde_json::json!({"command": "echo ok", "timeout_secs": 30});
        let result = ShellExecTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["exit_code"].as_i64().unwrap(), 0);
        assert!(result["stdout"].as_str().unwrap().contains("ok"));
    }

    #[test]
    fn test_shell_exec_with_cwd() {
        let input = serde_json::json!({
            "command": "pwd",
            "cwd": "/tmp"
        });
        let result = ShellExecTool.execute(&input, &SessionContext::test()).unwrap();

        assert_eq!(result["exit_code"].as_i64().unwrap(), 0);
        assert!(result["stdout"].as_str().unwrap().trim().ends_with("tmp"));
    }

    #[test]
    fn an_abandoned_command_is_killed_and_does_not_finish() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("finished");
        let flag = Arc::new(AtomicBool::new(false));
        let raiser = {
            let flag = flag.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                flag.store(true, Ordering::SeqCst);
            })
        };
        let _scope = crate::cancel::enter(flag);
        let started = Instant::now();
        let input = serde_json::json!({
            "command": format!("sleep 5; touch {}", marker.display()),
            "cwd": dir.path().to_string_lossy(),
        });
        let err = ShellExecTool.execute(&input, &SessionContext::test()).unwrap_err();
        raiser.join().unwrap();
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "stopped promptly, took {:?}",
            started.elapsed()
        );
        std::thread::sleep(Duration::from_millis(5300));
        assert!(!marker.exists(), "the command was killed, so it never got to touch the file");
    }

    #[test]
    fn a_command_with_no_cancel_flag_runs_to_completion_as_before() {
        let input = serde_json::json!({"command": "sleep 0.2; echo done"});
        let result = ShellExecTool.execute(&input, &SessionContext::test()).unwrap();
        assert!(result["stdout"].as_str().unwrap().contains("done"));
    }

    #[cfg(unix)]
    #[test]
    fn test_shell_exec_applies_path_override() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("drift-custom-path-tool");
        std::fs::write(&bin, "#!/bin/sh\necho custom-ok\n").unwrap();
        let mut perms = std::fs::metadata(&bin).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&bin, perms).unwrap();

        let mut ctx = SessionContext::test();
        ctx.cwd = dir.path().to_path_buf();
        ctx.path_override = Some(
            std::env::join_paths([
                dir.path(),
                std::path::Path::new("/usr/bin"),
                std::path::Path::new("/bin"),
            ])
            .unwrap(),
        );
        let input = serde_json::json!({"command": "drift-custom-path-tool"});
        let result = ShellExecTool.execute(&input, &ctx).unwrap();
        assert_eq!(result["exit_code"].as_i64().unwrap(), 0, "{result:?}");
        assert_eq!(result["stdout"].as_str().unwrap().trim(), "custom-ok");
    }
}
