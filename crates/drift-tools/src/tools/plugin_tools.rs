//! Plugin-namespaced `command` and `agent` tools, letting the model invoke
//! a plugin's packaged prompt templates (`command`) or switch the active
//! session identity (`agent`) directly via tool call, mirroring the
//! `/cmd:<plugin>:<command>` and `/agent:<plugin>:<agent>` slash forms
//! (see `drift`'s `plugin_invoke` module) without requiring the user to
//! type them.
//!
//! Both tools accept a fully-qualified `plugin:name` argument to reach a
//! specific plugin's content. `command` additionally accepts a bare,
//! unqualified name (mirroring [`crate::tools::claude::SkillTool`]'s own
//! unqualified-name fallback) to search the local, non-plugin `commands/`
//! roots ([`plugin_content::read_local_command`]) instead. `agent` has no
//! such fallback for a bare name -- unlike commands/skills, switching the
//! session's *active* identity to an unqualified name would be ambiguous
//! with `drift`'s own `--agent`/`default_agent` config-driven selection
//! (a separate, `drift`-crate-only mechanism this crate has no visibility
//! into), so `agent` requires the explicit `plugin:name` form.

use crate::Tool;
use crate::plugin_content;
use crate::plugins_config::PluginsConfig;
use drift_core::SessionContext;
use schemars::Schema;

/// Bridges this crate's synchronous [`Tool::execute`] to
/// [`drift_core::session::SessionManager`]'s async API. Mirrors the
/// identically-named helper in `drift`'s `memory_tools.rs`.
fn block_on<F: std::future::Future>(f: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => tokio::task::block_in_place(|| handle.block_on(f)),
        Err(_) => tokio::runtime::Runtime::new().unwrap().block_on(f),
    }
}

/// Splits a `plugin:name` argument into its two parts, erroring with a
/// usage message when the `:` separator (or either side) is missing.
fn split_plugin_qualified<'a>(
    field: &str,
    value: &'a str,
) -> Result<(&'a str, &'a str), Box<dyn std::error::Error + Send + Sync>> {
    match value.split_once(':') {
        Some((plugin, name)) if !plugin.is_empty() && !name.is_empty() => Ok((plugin, name)),
        _ => Err(format!(
            "'{field}' must be in the fully-qualified `plugin:name` form (got '{value}')"
        )
        .into()),
    }
}

// ---------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------

/// Invoke a plugin's packaged command (prompt template) by name.
pub struct CommandTool;

impl Tool for CommandTool {
    fn name(&self) -> &str {
        "command"
    }

    fn description(&self) -> &str {
        "Load a command (a packaged prompt template) and treat its content \
         as a new instruction to follow, alongside any `args` given.\n\n\
         Set `command` to either a bare name (searched in the local, \
         non-plugin `commands/` directories) or the fully-qualified \
         `plugin:command` form (e.g. `demo:plan`) to load from a specific \
         installed plugin; use `plugin list` or the `/cmd:<plugin>` \
         listing form first if you don't already know the exact name. Set \
         `args` to pass optional extra context the command's template \
         should take into account."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "A bare command name, or the fully-qualified `plugin:command` form. Do not guess names."
                },
                "args": {
                    "type": "string",
                    "description": "Optional extra context/arguments for the command"
                }
            },
            "required": ["command"]
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        execute_command_at(input, ctx, &PluginsConfig::global_config_path())
    }
}

/// Testable core of [`CommandTool::execute`]: takes an explicit config-file
/// path so tests never touch the real `~/.drift/plugins.yaml` (and never
/// need to mutate the process-global `HOME` env var, which would race with
/// other tests and any plugins actually installed on the host).
fn execute_command_at(
    input: &serde_json::Value,
    ctx: &SessionContext,
    config_path: &std::path::Path,
) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
    let name = input
        .get("command")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("'command' is required")?;
    let args = input.get("args").and_then(|v| v.as_str()).map(str::to_string);

    let content = match name.split_once(':') {
        Some((plugin, cmd)) if !plugin.is_empty() && !cmd.is_empty() => {
            let cfg = PluginsConfig::load_from(config_path)
                .map_err(|e| format!("failed to load plugin registry: {e}"))?;
            plugin_content::read_command(&cfg, plugin, cmd)?
        }
        _ => {
            let home = dirs::home_dir();
            plugin_content::read_local_command(&ctx.cwd, home.as_deref(), name)
                .map_err(Box::<dyn std::error::Error + Send + Sync>::from)?
        }
    };

    Ok(serde_json::json!({
        "invoked": true,
        "command": name,
        "args": args,
        "content": content,
    }))
}

// ---------------------------------------------------------------------------
// Agent
// ---------------------------------------------------------------------------

/// Switch the active session's identity to a plugin-provided agent by
/// replacing its system prompt, mirroring `/agent:<plugin>:<agent>`.
pub struct AgentTool;

impl Tool for AgentTool {
    fn name(&self) -> &str {
        "agent"
    }

    fn description(&self) -> &str {
        "Switch this session's active identity to a plugin-provided agent, \
         replacing the system prompt that governs subsequent turns. Use \
         this when the user asks to delegate to, or become, a specific \
         named agent from an installed plugin; the rest of the \
         conversation history is preserved unchanged. Agents are looked \
         up in an installed plugin's `agents/` directory; use `plugin \
         list` or the `/agent:<plugin>` listing form first if you don't \
         already know the exact name.\n\n\
         Set `agent` to the fully-qualified `plugin:agent` form (e.g. \
         `demo:reviewer`)."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "agent": {
                    "type": "string",
                    "description": "Fully-qualified `plugin:agent` name. Do not guess names."
                }
            },
            "required": ["agent"]
        }))
        .unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        execute_agent_at(input, ctx, &PluginsConfig::global_config_path())
    }
}

/// Testable core of [`AgentTool::execute`]; see [`execute_command_at`] for
/// why `config_path` is threaded through explicitly.
fn execute_agent_at(
    input: &serde_json::Value,
    ctx: &SessionContext,
    config_path: &std::path::Path,
) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
    let qualified = input
        .get("agent")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .ok_or("'agent' is required")?;
    let (plugin, name) = split_plugin_qualified("agent", qualified)?;

    let cfg = PluginsConfig::load_from(config_path)
        .map_err(|e| format!("failed to load plugin registry: {e}"))?;
    let system_prompt = plugin_content::read_agent(&cfg, plugin, name)?;

    let session_manager = ctx
        .session_manager
        .as_ref()
        .ok_or("agent switching is unavailable in this context (no session manager)")?;

    block_on(session_manager.switch_system_prompt(&ctx.session_id, &system_prompt))
        .map_err(|e| format!("failed to switch session identity: {e}"))?;

    Ok(serde_json::json!({
        "switched": true,
        "agent": qualified,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugins_config::PluginConfig;
    use drift_core::{SessionId, SessionManager};
    use std::collections::HashMap;

    fn write_plugins_yaml(
        dir: &std::path::Path,
        plugins: HashMap<String, PluginConfig>,
    ) -> std::path::PathBuf {
        let cfg = PluginsConfig { plugins };
        let path = dir.join("plugins.yaml");
        cfg.save_to(&path).unwrap();
        path
    }

    #[test]
    fn command_tool_reads_plugin_command() {
        let tmp = tempfile::tempdir().unwrap();
        let commands_dir = tmp.path().join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        std::fs::write(commands_dir.join("plan.md"), "---\nname: plan\n---\nplan body").unwrap();

        let mut plugins = HashMap::new();
        plugins.insert(
            "demo".to_string(),
            PluginConfig {
                source: "local".to_string(),
                root: tmp.path().to_path_buf(),
                agents_dir: None,
                commands_dir: Some(commands_dir),
                skills_dir: None,
            },
        );
        let config_path = write_plugins_yaml(tmp.path(), plugins);

        let input = serde_json::json!({"command": "demo:plan"});
        let result = execute_command_at(&input, &SessionContext::test(), &config_path).unwrap();
        assert_eq!(result["content"], "plan body");
        assert_eq!(result["invoked"], true);
    }

    #[test]
    fn command_tool_unqualified_name_falls_back_to_local_search() {
        let tmp = tempfile::tempdir().unwrap();
        let commands_dir = tmp.path().join(".drift").join("commands");
        std::fs::create_dir_all(&commands_dir).unwrap();
        std::fs::write(commands_dir.join("plan.md"), "local plan body").unwrap();

        let ctx = SessionContext {
            session_id: drift_core::SessionId("test".to_string()),
            session_dir: tmp.path().to_path_buf(),
            cwd: tmp.path().to_path_buf(),
            session_manager: None,
            path_override: None,
        };
        let config_path = tmp.path().join("plugins.yaml");
        let input = serde_json::json!({"command": "plan"});
        let result = execute_command_at(&input, &ctx, &config_path).unwrap();
        assert_eq!(result["content"], "local plan body");
    }

    #[test]
    fn command_tool_unqualified_name_not_found_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = SessionContext {
            session_id: drift_core::SessionId("test".to_string()),
            session_dir: tmp.path().to_path_buf(),
            cwd: tmp.path().to_path_buf(),
            session_manager: None,
            path_override: None,
        };
        let config_path = tmp.path().join("plugins.yaml");
        let input = serde_json::json!({"command": "missing"});
        let err = execute_command_at(&input, &ctx, &config_path).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn agent_tool_errors_without_session_manager() {
        let tmp = tempfile::tempdir().unwrap();
        let agents_dir = tmp.path().join("agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(agents_dir.join("reviewer.md"), "---\nname: reviewer\n---\nbe a reviewer")
            .unwrap();

        let mut plugins = HashMap::new();
        plugins.insert(
            "demo".to_string(),
            PluginConfig {
                source: "local".to_string(),
                root: tmp.path().to_path_buf(),
                agents_dir: Some(agents_dir),
                commands_dir: None,
                skills_dir: None,
            },
        );
        let config_path = write_plugins_yaml(tmp.path(), plugins);

        let input = serde_json::json!({"agent": "demo:reviewer"});
        let err = execute_agent_at(&input, &SessionContext::test(), &config_path).unwrap_err();
        assert!(err.to_string().contains("session manager"));
    }

    #[test]
    fn agent_tool_switches_system_prompt_when_session_manager_present() {
        let tmp = tempfile::tempdir().unwrap();
        let agents_dir = tmp.path().join("agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(agents_dir.join("reviewer.md"), "---\nname: reviewer\n---\nbe a reviewer")
            .unwrap();

        let mut plugins = HashMap::new();
        plugins.insert(
            "demo".to_string(),
            PluginConfig {
                source: "local".to_string(),
                root: tmp.path().to_path_buf(),
                agents_dir: Some(agents_dir),
                commands_dir: None,
                skills_dir: None,
            },
        );
        let config_path = write_plugins_yaml(tmp.path(), plugins);

        let manager = SessionManager::new();
        let session_id = SessionId("agent-tool-test".to_string());
        block_on(async {
            manager.create_session_with_id("agent-tool-test", "Agent Tool Test".to_string()).await;
            manager
                .add_message(
                    &session_id,
                    aisdk::core::messages::Message::System("old prompt".into()),
                )
                .await
                .unwrap();
        });

        let ctx = SessionContext {
            session_id: session_id.clone(),
            session_dir: tmp.path().to_path_buf(),
            cwd: tmp.path().to_path_buf(),
            session_manager: Some(manager.clone()),
            path_override: None,
        };

        let input = serde_json::json!({"agent": "demo:reviewer"});
        let result = execute_agent_at(&input, &ctx, &config_path).unwrap();
        assert_eq!(result["switched"], true);

        let messages = block_on(manager.get_messages(&session_id)).unwrap();
        match &messages[0] {
            aisdk::core::messages::Message::System(s) => assert_eq!(s.content, "be a reviewer"),
            other => panic!("expected System message, got {other:?}"),
        }
    }
}
