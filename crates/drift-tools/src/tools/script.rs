//! Drift Script execution tool for the Drift AI agent.
//!
//! Enables the LLM to execute inline Drift Script code as a tool call,
//! with access to the full B1 stdlib (fs, shell, http, log, console).

use crate::{Tool, ToolError};
use drift_core::SessionContext;
use drift_core::permissions::Permission;

/// Executes an inline Drift Script and returns the result.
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

        let rt = tokio::runtime::Runtime::new()
            .map_err(|e| ToolError::ExecutionError(format!("failed to create runtime: {}", e)))?;

        rt.block_on(async {
            let stmts = drift_script::ScriptParser::new()
                .parse(source)
                .map_err(|e| ToolError::InvalidInput(format!("parse error: {}", e)))?;

            let env = std::sync::Arc::new(drift_script::Environment::new());
            let mut interpreter = drift_script::Interpreter::with_env(env)
                .with_source(Some(std::sync::Arc::new(source.to_string())));
            // `embedded()` (not `new()`): the script runs inside the agent's
            // own process, so `os.exit` must error instead of exiting.
            drift_script_stdlib::BindingRegistry::embedded().register_to(&interpreter);

            interpreter
                .evaluate(&stmts)
                .await
                .map_err(|e| ToolError::ExecutionError(format!("script execution error: {}", e)))?;

            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(serde_json::json!({"executed": true}))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
