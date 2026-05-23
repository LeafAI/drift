//! Shell execution tool for the Drift AI agent.

use crate::{Tool, ToolError};
use std::process::Command;

/// Executes a shell command and returns stdout, stderr, and exit code.
pub struct ShellExecTool;

impl Tool for ShellExecTool {
    fn name(&self) -> &str {
        "shell/exec"
    }

    fn description(&self) -> &str {
        "Executes a shell command and returns stdout, stderr, and exit code."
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
                }
            },
            "required": ["command"],
            "additionalProperties": false
        })).unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let command = input["command"]
            .as_str()
            .ok_or_else(|| ToolError::InvalidInput("missing 'command' field".into()))?;

        if command.trim().is_empty() {
            return Err(Box::new(ToolError::InvalidInput(
                "command must not be empty".into(),
            )));
        }

        let output = if let Some(cwd) = input["cwd"].as_str() {
            Command::new("sh")
                .arg("-c")
                .arg(command)
                .current_dir(cwd)
                .output()
                .map_err(|e| {
                    ToolError::ExecutionError(format!("failed to execute command: {}", e))
                })?
        } else {
            Command::new("sh")
                .arg("-c")
                .arg(command)
                .output()
                .map_err(|e| {
                    ToolError::ExecutionError(format!("failed to execute command: {}", e))
                })?
        };

        Ok(serde_json::json!({
            "stdout": String::from_utf8_lossy(&output.stdout).to_string(),
            "stderr": String::from_utf8_lossy(&output.stderr).to_string(),
            "exit_code": output.status.code()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_shell_exec_name() {
        assert_eq!(ShellExecTool.name(), "shell/exec");
    }

    #[test]
    fn test_shell_exec_echo() {
        let input = serde_json::json!({"command": "echo hello"});
        let result = ShellExecTool.execute(&input).unwrap();

        assert_eq!(result["exit_code"].as_i64().unwrap(), 0);
        assert!(result["stdout"].as_str().unwrap().contains("hello"));
    }

    #[test]
    fn test_shell_exec_missing_command() {
        let input = serde_json::json!({});
        let result = ShellExecTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_shell_exec_empty_command() {
        let input = serde_json::json!({"command": "   "});
        let result = ShellExecTool.execute(&input);
        assert!(result.is_err());
    }

    #[test]
    fn test_shell_exec_failing_command() {
        let input = serde_json::json!({"command": "exit 1"});
        let result = ShellExecTool.execute(&input).unwrap();

        assert_eq!(result["exit_code"].as_i64().unwrap(), 1);
    }

    #[test]
    fn test_shell_exec_stderr() {
        let input = serde_json::json!({"command": "echo error >&2"});
        let result = ShellExecTool.execute(&input).unwrap();

        assert!(result["stderr"].as_str().unwrap().contains("error"));
    }

    #[test]
    fn test_shell_exec_with_cwd() {
        let input = serde_json::json!({
            "command": "pwd",
            "cwd": "/tmp"
        });
        let result = ShellExecTool.execute(&input).unwrap();

        assert_eq!(result["exit_code"].as_i64().unwrap(), 0);
        assert!(result["stdout"].as_str().unwrap().trim().ends_with("tmp"));
    }
}
