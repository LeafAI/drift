//! Step-based Workflow Engine for the Drift AI agent framework.
//!
//! Replaces the static `LoopDefinition` template with a directed graph of typed
//! steps (`initialize`, `agent_turn`, `shell_command`, `http_call`, `mcp_call`,
//! `acp_session`, `evaluate`) whose transitions are evaluated by ordered regex
//! rules (first match wins).

use regex::Regex;
use serde::de::Error as _;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::SessionId;
use crate::observers::{StepContext, StepObserver};

/// The seven supported step types in a workflow.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum StepType {
    /// Set session context, inject system prompt.
    Initialize,
    /// One LLM interaction with optional tool calling.
    AgentTurn,
    /// Execute a shell command.
    ShellCommand,
    /// Make an HTTP / RPC request.
    HttpCall,
    /// Call an MCP tool on a connected server.
    McpCall,
    /// Spawn an independent ACP agent session.
    AcpSession,
    /// Check termination criteria, route to next step or end.
    Evaluate,
    /// Execute an inline Drift Script with full AI/ACP bindings.
    Script,
}

/// Ordered first-match routing rule. Built-in conditions (`on_complete`,
/// `on_success`, `on_failure`) and evaluate-specific conditions (`terminated`,
/// `continue`) are matched by name; everything else is treated as a regex
/// against the step output text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransitionRule {
    /// Condition expression — built-in literal or regex pattern.
    pub condition: String,
    /// Target step `id` or `"end"` to halt the workflow.
    pub next: String,
}

/// Global configuration shared by all steps (individual steps may override).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WorkflowGlobals {
    pub tools: Option<Vec<String>>,
    pub max_tool_iterations: Option<u32>,
    pub timeout_seconds: Option<u64>,
}

/// A single step in the workflow graph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Step {
    pub id: String,
    #[serde(rename = "type")]
    pub step_type: StepType,
    #[serde(default = "serde_json::Value::default")]
    pub config: serde_json::Value,
    #[serde(default)]
    pub transitions: Vec<TransitionRule>,
}

/// Serializable definition of a complete workflow (deserialized from YAML).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowDefinition {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub globals: WorkflowGlobals,
    pub steps: Vec<Step>,
}

impl WorkflowDefinition {
    pub fn from_yaml(yaml_str: &str) -> Result<Self, serde_yaml::Error> {
        serde_yaml::from_str(yaml_str)
    }

    pub fn from_file(path: &Path) -> Result<Self, serde_yaml::Error> {
        let content = fs::read_to_string(path)
            .map_err(|e| serde_yaml::Error::custom(format!("IO error: {}", e)))?;
        Self::from_yaml(&content)
    }
}

/// The result produced by executing one step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepOutput {
    pub step_id: String,
    pub success: bool,
    pub text: String,
    pub data: serde_json::Value,
}

/// An actively running workflow instance.
#[derive(Debug, Clone)]
pub struct ActiveWorkflow {
    pub session_id: SessionId,
    pub definition: WorkflowDefinition,
    pub iteration_count: u32,
    pub step_outputs: HashMap<String, StepOutput>,
}

/// Errors that can occur during workflow execution.
#[derive(Debug, Clone)]
pub enum WorkflowError {
    SessionAlreadyActive(SessionId),
    WorkflowNotFound(SessionId),
    StepNotFound(String),
}

impl fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SessionAlreadyActive(id) => write!(f, "session already active: {}", id.0),
            Self::WorkflowNotFound(id) => write!(f, "workflow not found for session: {}", id.0),
            Self::StepNotFound(id) => write!(f, "step not found: {}", id),
        }
    }
}

impl std::error::Error for WorkflowError {}

/// Manages the lifecycle of active workflow instances.
#[derive(Default)]
pub struct WorkflowEngine {
    pub active_workflows: HashMap<SessionId, ActiveWorkflow>,
    observers: Vec<Box<dyn StepObserver>>,
}

impl fmt::Debug for WorkflowEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkflowEngine")
            .field("active_workflows", &self.active_workflows)
            .field("observer_count", &self.observers.len())
            .finish()
    }
}

impl WorkflowEngine {
    pub fn new() -> Self {
        Self { active_workflows: HashMap::new(), observers: Vec::new() }
    }

    /// Registers a new observer to receive step lifecycle callbacks.
    ///
    /// Observers are called in registration order during step execution.
    /// A panic in one observer will not affect other observers.
    pub fn register_observer(&mut self, observer: Box<dyn StepObserver>) {
        self.observers.push(observer);
    }

    /// Removes all registered observers.
    pub fn clear_observers(&mut self) {
        self.observers.clear();
    }

    /// Returns the number of registered observers.
    pub fn observer_count(&self) -> usize {
        self.observers.len()
    }

    fn notify_step_start(&self, session_id: &SessionId, step: &Step, context: &StepContext) {
        for observer in &self.observers {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_step_start(session_id, step, context);
            }));
            if let Err(e) = result {
                tracing::error!("Observer panicked in on_step_start: {:?}", e);
            }
        }
    }

    fn notify_step_end(
        &self,
        session_id: &SessionId,
        step: &Step,
        output: &StepOutput,
        duration: Duration,
        context: &StepContext,
    ) {
        for observer in &self.observers {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_step_end(session_id, step, output, duration, context);
            }));
            if let Err(e) = result {
                tracing::error!("Observer panicked in on_step_end: {:?}", e);
            }
        }
    }

    fn notify_step_error(
        &self,
        session_id: &SessionId,
        step: &Step,
        error: &dyn fmt::Display,
        duration: Duration,
        context: &StepContext,
    ) {
        for observer in &self.observers {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_step_error(session_id, step, error, duration, context);
            }));
            if let Err(e) = result {
                tracing::error!("Observer panicked in on_step_error: {:?}", e);
            }
        }
    }

    /// Start a new workflow for the given session.
    pub fn start_workflow(
        &mut self,
        session_id: SessionId,
        definition: WorkflowDefinition,
    ) -> Result<(), WorkflowError> {
        if self.active_workflows.contains_key(&session_id) {
            return Err(WorkflowError::SessionAlreadyActive(session_id));
        }
        let workflow = ActiveWorkflow {
            session_id: session_id.clone(),
            definition,
            iteration_count: 0,
            step_outputs: HashMap::new(),
        };
        self.active_workflows.insert(session_id, workflow);
        Ok(())
    }

    /// Look up an active workflow by session id.
    pub fn get_workflow(&self, session_id: &SessionId) -> Option<&ActiveWorkflow> {
        self.active_workflows.get(session_id)
    }

    /// Update an active workflow in the engine, replacing the existing entry.
    pub fn update_workflow(&mut self, session_id: &SessionId, workflow: ActiveWorkflow) {
        self.active_workflows.insert(session_id.clone(), workflow);
    }

    /// Remove and return a completed / cancelled workflow.
    pub fn remove_workflow(&mut self, session_id: &SessionId) -> Option<ActiveWorkflow> {
        self.active_workflows.remove(session_id)
    }

    /// Executes a step with observer notifications, ensuring panic isolation.
    ///
    /// This method wraps the provided executor function with observer lifecycle
    /// callbacks. All observer calls are wrapped in `catch_unwind` to ensure
    /// a panic in one observer does not affect step execution or other observers.
    ///
    /// # Arguments
    /// * `session_id` - The session identifier
    /// * `step` - The step to execute
    /// * `context` - Execution context for observers
    /// * `executor` - Async function that performs the actual step execution
    ///
    /// # Returns
    /// The step output on success, or the error on failure.
    pub async fn execute_step_with_observers<F, Fut, E>(
        &self,
        session_id: &SessionId,
        step: &Step,
        context: &StepContext,
        executor: F,
    ) -> Result<StepOutput, E>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<StepOutput, E>>,
        E: fmt::Display,
    {
        self.notify_step_start(session_id, step, context);

        let start = Instant::now();
        let result = executor().await;
        let duration = start.elapsed();

        match &result {
            Ok(output) => {
                self.notify_step_end(session_id, step, output, duration, context);
            }
            Err(error) => {
                self.notify_step_error(session_id, step, error, duration, context);
            }
        }

        result
    }

    /// Evaluate transition rules in order against `output`. Returns the first
    /// matching `next` target, or `None` if no rule matches.
    pub fn evaluate_transitions(
        transitions: &[TransitionRule],
        output: &StepOutput,
    ) -> Option<String> {
        for rule in transitions {
            let matched = match rule.condition.as_str() {
                "on_complete" => true,
                "on_success" => output.success,
                "on_failure" => !output.success,
                "on_timeout" => output.text.to_lowercase().contains("timeout"),
                "terminated" => {
                    output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap_or(false)
                        || output.text.to_lowercase().contains("complete")
                        || output.text.to_lowercase().contains("finished")
                }
                "continue" => true,
                cond if cond.contains("==") => {
                    let parts: Vec<&str> = cond.splitn(2, "==").map(|s| s.trim()).collect();
                    if parts.len() == 2 {
                        output
                            .data
                            .get(parts[0])
                            .and_then(|v| v.as_str())
                            .map(|v| v == parts[1])
                            .unwrap_or(false)
                    } else {
                        false
                    }
                }
                cond => Regex::new(cond).is_ok_and(|re| re.is_match(&output.text)),
            };
            if matched {
                return Some(rule.next.clone());
            }
        }
        None
    }
}

/// Source of a loaded workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowSource {
    Custom,
    Project,
    Global,
}

impl fmt::Display for WorkflowSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            WorkflowSource::Custom => write!(f, "custom"),
            WorkflowSource::Project => write!(f, "project"),
            WorkflowSource::Global => write!(f, "global"),
        }
    }
}

/// Loads workflow YAML files from custom, project-local, and global directories.
///
/// Priority order:
/// 1. Custom: `<custom_dir>/<name>/loop.yaml` (if custom dir specified)
/// 2. Project-local: `./.drift/loops/<name>/loop.yaml`
/// 3. Global: `~/.drift/loops/<name>/loop.yaml`
/// 4. Legacy fallback: `./.drift/loops/<name>.yaml` (project single file)
/// 5. Legacy fallback: `~/.drift/loops/<name>.yaml` (global single file)
#[derive(Debug, Clone)]
pub struct WorkflowLoader {
    custom_loops_dir: Option<PathBuf>,
    project_loops_dir: PathBuf,
    global_loops_dir: PathBuf,
}

impl WorkflowLoader {
    pub fn new() -> Self {
        let project_loops_dir = std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(".drift")
            .join("loops");

        let global_loops_dir =
            dirs::home_dir().unwrap_or_else(|| PathBuf::from(".")).join(".drift").join("loops");

        Self { custom_loops_dir: None, project_loops_dir, global_loops_dir }
    }

    pub fn with_custom_dir<P: AsRef<Path>>(dir: P) -> Self {
        let mut loader = Self::new();
        loader.custom_loops_dir = Some(dir.as_ref().to_path_buf());
        loader
    }

    pub fn project_loops_dir(&self) -> &Path {
        &self.project_loops_dir
    }

    pub fn global_loops_dir(&self) -> &Path {
        &self.global_loops_dir
    }

    pub fn custom_loops_dir(&self) -> Option<&Path> {
        self.custom_loops_dir.as_deref()
    }

    #[cfg(test)]
    pub fn with_paths<P: AsRef<Path>, Q: AsRef<Path>>(project_dir: P, global_dir: Q) -> Self {
        Self {
            custom_loops_dir: None,
            project_loops_dir: project_dir.as_ref().to_path_buf(),
            global_loops_dir: global_dir.as_ref().to_path_buf(),
        }
    }

    #[cfg(test)]
    pub fn with_all_paths<P: AsRef<Path>, Q: AsRef<Path>, R: AsRef<Path>>(
        custom_dir: P,
        project_dir: Q,
        global_dir: R,
    ) -> Self {
        Self {
            custom_loops_dir: Some(custom_dir.as_ref().to_path_buf()),
            project_loops_dir: project_dir.as_ref().to_path_buf(),
            global_loops_dir: global_dir.as_ref().to_path_buf(),
        }
    }

    fn load_workflows_from_dir(&self, dir: &Path) -> HashMap<String, WorkflowDefinition> {
        let mut workflows = HashMap::new();

        if !dir.exists() {
            return workflows;
        }

        let entries = match fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return workflows,
        };

        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();

            if path.is_dir() {
                let loop_yaml = path.join("loop.yaml");
                if loop_yaml.exists() {
                    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                        continue;
                    };
                    match self.load_and_validate(&loop_yaml) {
                        Ok(def) => {
                            workflows.insert(name.to_string(), def);
                        }
                        Err(e) => {
                            tracing::warn!("Skipping invalid workflow '{}': {}", name, e);
                        }
                    }
                }
            }

            if path.is_file() {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if ext != "yaml" && ext != "yml" {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                match self.load_and_validate(&path) {
                    Ok(def) => {
                        workflows.insert(stem.to_string(), def);
                    }
                    Err(e) => {
                        tracing::warn!("Skipping invalid workflow '{}': {}", stem, e);
                    }
                }
            }
        }

        workflows
    }

    pub fn load_all_with_source(
        &self,
    ) -> Result<Vec<(String, WorkflowDefinition, WorkflowSource)>, serde_yaml::Error> {
        let mut workflows: HashMap<String, (WorkflowDefinition, WorkflowSource)> = HashMap::new();

        let global_workflows = self.load_workflows_from_dir(&self.global_loops_dir);
        for (name, def) in global_workflows {
            workflows.insert(name, (def, WorkflowSource::Global));
        }

        let project_workflows = self.load_workflows_from_dir(&self.project_loops_dir);
        for (name, def) in project_workflows {
            workflows.insert(name, (def, WorkflowSource::Project));
        }

        if let Some(custom_dir) = &self.custom_loops_dir {
            let custom_workflows = self.load_workflows_from_dir(custom_dir);
            for (name, def) in custom_workflows {
                workflows.insert(name, (def, WorkflowSource::Custom));
            }
        }

        let mut result: Vec<(String, WorkflowDefinition, WorkflowSource)> =
            workflows.into_iter().map(|(name, (def, source))| (name, def, source)).collect();
        result.sort_by(|a, b| a.0.cmp(&b.0));

        Ok(result)
    }

    pub fn load_all(&self) -> Result<HashMap<String, WorkflowDefinition>, serde_yaml::Error> {
        let mut workflows = HashMap::new();

        let global_workflows = self.load_workflows_from_dir(&self.global_loops_dir);
        workflows.extend(global_workflows);

        let project_workflows = self.load_workflows_from_dir(&self.project_loops_dir);
        workflows.extend(project_workflows);

        if let Some(custom_dir) = &self.custom_loops_dir {
            let custom_workflows = self.load_workflows_from_dir(custom_dir);
            workflows.extend(custom_workflows);
        }

        Ok(workflows)
    }

    fn load_and_validate(&self, path: &Path) -> Result<WorkflowDefinition, serde_yaml::Error> {
        let workflow = WorkflowDefinition::from_file(path)?;
        crate::workflow_validation::validate_workflow(&workflow).map_err(|errors| {
            let messages: Vec<String> = errors.iter().map(|e| e.to_string()).collect();
            serde_yaml::Error::custom(messages.join("; "))
        })?;
        Ok(workflow)
    }

    pub fn load(&self, name: &str) -> Result<WorkflowDefinition, serde_yaml::Error> {
        if let Some(custom_dir) = &self.custom_loops_dir {
            let custom_new_path = custom_dir.join(name).join("loop.yaml");
            if custom_new_path.exists() {
                return self.load_and_validate(&custom_new_path);
            }
        }

        let project_new_path = self.project_loops_dir.join(name).join("loop.yaml");
        if project_new_path.exists() {
            return self.load_and_validate(&project_new_path);
        }

        let global_new_path = self.global_loops_dir.join(name).join("loop.yaml");
        if global_new_path.exists() {
            return self.load_and_validate(&global_new_path);
        }

        let project_legacy_yaml = self.project_loops_dir.join(format!("{}.yaml", name));
        let project_legacy_yml = self.project_loops_dir.join(format!("{}.yml", name));

        if project_legacy_yaml.exists() {
            return self.load_and_validate(&project_legacy_yaml);
        }
        if project_legacy_yml.exists() {
            return self.load_and_validate(&project_legacy_yml);
        }

        let global_legacy_yaml = self.global_loops_dir.join(format!("{}.yaml", name));
        let global_legacy_yml = self.global_loops_dir.join(format!("{}.yml", name));

        if global_legacy_yaml.exists() {
            return self.load_and_validate(&global_legacy_yaml);
        }
        if global_legacy_yml.exists() {
            return self.load_and_validate(&global_legacy_yml);
        }

        Err(serde_yaml::Error::custom(format!("workflow not found: {}", name)))
    }
}

impl Default for WorkflowLoader {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_step_type_serde_rename() {
        let yaml = "initialize";
        let ty: StepType = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(ty, StepType::Initialize);

        let json = serde_json::to_string(&StepType::AgentTurn).unwrap();
        assert_eq!(json, "\"agent_turn\"");
    }

    #[test]
    fn test_all_step_types_roundtrip() {
        for ty in [
            StepType::Initialize,
            StepType::AgentTurn,
            StepType::ShellCommand,
            StepType::HttpCall,
            StepType::McpCall,
            StepType::AcpSession,
            StepType::Evaluate,
            StepType::Script,
        ] {
            let json = serde_json::to_string(&ty).unwrap();
            let back: StepType = serde_json::from_str(&json).unwrap();
            assert_eq!(ty, back);
        }
    }

    #[test]
    fn test_transition_rule_serde() {
        let yaml = r#"
condition: on_complete
next: agent_step
"#;
        let rule: TransitionRule = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(rule.condition, "on_complete");
        assert_eq!(rule.next, "agent_step");

        let json = serde_json::to_string(&rule).unwrap();
        let back: TransitionRule = serde_json::from_str(&json).unwrap();
        assert_eq!(back.condition, "on_complete");
        assert_eq!(back.next, "agent_step");
    }

    #[test]
    fn test_transition_rule_regex_condition() {
        let yaml = r#"
condition: "error.*"
next: fallback
"#;
        let rule: TransitionRule = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(rule.condition, "error.*");
        assert_eq!(rule.next, "fallback");
    }

    #[test]
    fn test_workflow_globals_defaults() {
        let globals = WorkflowGlobals::default();
        assert!(globals.tools.is_none());
        assert!(globals.max_tool_iterations.is_none());
        assert!(globals.timeout_seconds.is_none());
    }

    #[test]
    fn test_workflow_globals_yaml_partial() {
        let yaml = r#"
tools:
  - file_read
  - file_write
max_tool_iterations: 5
"#;
        let globals: WorkflowGlobals = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(globals.tools, Some(vec!["file_read".to_string(), "file_write".to_string()]));
        assert_eq!(globals.max_tool_iterations, Some(5));
        assert!(globals.timeout_seconds.is_none());
    }

    #[test]
    fn test_step_default_config_and_transitions() {
        let yaml = r#"
id: test_step
type: shell_command
"#;
        let step: Step = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(step.id, "test_step");
        assert_eq!(step.step_type, StepType::ShellCommand);
        assert_eq!(step.config, serde_json::Value::Null);
        assert!(step.transitions.is_empty());
    }

    #[test]
    fn test_workflow_definition_yaml_deserialization() {
        let yaml = r#"
name: coding
description: "Code generation workflow"
globals:
  tools: [file_read, file_write]
  max_tool_iterations: 5
  timeout_seconds: 300
steps:
  - id: init
    type: initialize
    config:
      goal: "Write correct code"
    transitions:
      - condition: on_complete
        next: agent_step
  - id: agent_step
    type: agent_turn
    config:
      prompt: "What approach will you take?"
    transitions:
      - condition: on_complete
        next: check
  - id: check
    type: evaluate
    config:
      max_iterations: 20
      goal_check_prompt: "Is the code complete and tested?"
      no_tool_calls: true
    transitions:
      - condition: terminated
        next: end
      - condition: continue
        next: agent_step
"#;
        let wf: WorkflowDefinition = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(wf.name, "coding");
        assert_eq!(wf.description.as_deref(), Some("Code generation workflow"));
        assert_eq!(wf.steps.len(), 3);

        let init = &wf.steps[0];
        assert_eq!(init.id, "init");
        assert_eq!(init.step_type, StepType::Initialize);
        assert_eq!(init.transitions.len(), 1);
        assert_eq!(init.transitions[0].condition, "on_complete");
        assert_eq!(init.transitions[0].next, "agent_step");

        let agent = &wf.steps[1];
        assert_eq!(agent.step_type, StepType::AgentTurn);

        let check = &wf.steps[2];
        assert_eq!(check.step_type, StepType::Evaluate);
        assert_eq!(check.transitions.len(), 2);
        assert_eq!(check.transitions[0].condition, "terminated");
        assert_eq!(check.transitions[0].next, "end");
        assert_eq!(check.transitions[1].condition, "continue");
        assert_eq!(check.transitions[1].next, "agent_step");

        assert_eq!(wf.globals.tools.unwrap(), vec!["file_read", "file_write"]);
        assert_eq!(wf.globals.max_tool_iterations, Some(5));
        assert_eq!(wf.globals.timeout_seconds, Some(300));
    }

    #[test]
    fn test_workflow_definition_minimal() {
        let yaml = r#"
name: minimal
steps:
  - id: s1
    type: shell_command
"#;
        let wf: WorkflowDefinition = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(wf.name, "minimal");
        assert_eq!(wf.steps.len(), 1);
        assert!(wf.description.is_none());
    }

    #[test]
    fn test_full_workflow_serde_roundtrip() {
        let wf = WorkflowDefinition {
            name: "test".into(),
            description: Some("A test workflow".into()),
            globals: WorkflowGlobals {
                tools: Some(vec!["shell_exec".into()]),
                max_tool_iterations: Some(3),
                timeout_seconds: Some(120),
            },
            steps: vec![Step {
                id: "init".into(),
                step_type: StepType::Initialize,
                config: serde_json::json!({"goal": "test"}),
                transitions: vec![TransitionRule {
                    condition: "on_complete".into(),
                    next: "end".into(),
                }],
            }],
        };
        let yaml = serde_yaml::to_string(&wf).unwrap();
        let back: WorkflowDefinition = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(back.name, "test");
        assert_eq!(back.steps.len(), 1);
        assert_eq!(back.steps[0].transitions[0].next, "end");
    }

    #[test]
    fn test_step_output_serde() {
        let output = StepOutput {
            step_id: "s1".into(),
            success: true,
            text: "done".into(),
            data: serde_json::json!({"exit_code": 0}),
        };
        let json = serde_json::to_string(&output).unwrap();
        let back: StepOutput = serde_json::from_str(&json).unwrap();
        assert_eq!(back.step_id, "s1");
        assert!(back.success);
        assert_eq!(back.text, "done");
    }

    #[test]
    fn test_aia_pm_workflow_deserialize_and_validate() {
        let yaml = r#"name: aia-pm
description: >
  AI Agent PM — two-loop architecture:
  Outer loop (this workflow): glance → delegate → verify → record → evaluate
  Inner loop (.drift/loops/trae-delegate/loop.yaml): Ctrl+N → type → send → monitor ⇄ export
globals:
  tools: [file_read, file_write, file_grep, file_glob, file_edit, shell_exec]
  max_tool_iterations: 30
  timeout_seconds: 600
steps:
  - id: init
    type: initialize
    config:
      goal: >
        Execute the aia-pm development loop.
      system_prompt: >
        You are an AI PM orchestrating development through a two-loop architecture.
    transitions:
      - condition: on_complete
        next: glance

  - id: glance
    type: agent_turn
    config:
      tools: [shell_exec]
      max_tool_iterations: 5
    transitions:
      - condition: on_complete
        next: delegate

  - id: delegate
    type: acp_session
    config:
      prompt: >
        You are invoking the trae-delegate sub-loop to execute the task picked above.
    transitions:
      - condition: on_complete
        next: verify

  - id: verify
    type: shell_command
    config:
      command: "sh"
      args: ["-c", "cargo test --workspace"]
    transitions:
      - condition: on_success
        next: record
      - condition: on_failure
        next: do_work

  - id: do_work
    type: agent_turn
    config:
      tools: [file_read, file_write, file_grep, file_glob, file_edit, shell_exec]
      max_tool_iterations: 30
    transitions:
      - condition: on_complete
        next: verify

  - id: record
    type: agent_turn
    config:
      tools: [shell_exec]
      max_tool_iterations: 5
    transitions:
      - condition: on_complete
        next: evaluate

  - id: evaluate
    type: evaluate
    config:
      max_iterations: 10
      goal_check_prompt: >
        Review the iteration just completed.
      no_tool_calls: true
    transitions:
      - condition: terminated
        next: end
      - condition: continue
        next: glance
"#;
        let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
        assert_eq!(wf.name, "aia-pm");
        assert!(
            wf.description.as_ref().is_some_and(|d| d.contains("PM")),
            "Description should mention PM"
        );
        assert!(wf.steps.len() >= 7, "Should have at least 7 steps, got {}", wf.steps.len());
        // Verify required step types exist
        let has_init = wf.steps.iter().any(|s| s.step_type == StepType::Initialize);
        let has_eval = wf.steps.iter().any(|s| s.step_type == StepType::Evaluate);
        let has_shell = wf.steps.iter().any(|s| s.step_type == StepType::ShellCommand);
        let has_agent = wf.steps.iter().any(|s| s.step_type == StepType::AgentTurn);
        let has_acp = wf.steps.iter().any(|s| s.step_type == StepType::AcpSession);
        assert!(has_init, "Must have initialize step (init)");
        assert!(has_eval, "Must have evaluate step");
        assert!(has_shell, "Must have shell_command step (verify)");
        assert!(has_agent, "Must have agent_turn steps (glance, do_work, record)");
        assert!(has_acp, "Must have acp_session step (delegate to Trae CN)");
        // Verify the delegate step routes to verify
        let delegate = wf.steps.iter().find(|s| s.id == "delegate").unwrap();
        assert_eq!(delegate.step_type, StepType::AcpSession);
        assert!(
            delegate.transitions.iter().any(|t| t.next == "verify"),
            "delegate must transition to verify"
        );
        // Verify do_work is the fallback (verify failure → do_work)
        let verify = wf.steps.iter().find(|s| s.id == "verify").unwrap();
        assert!(
            verify.transitions.iter().any(|t| t.next == "do_work"),
            "verify must have fallback to do_work on failure"
        );
        // Validate
        crate::workflow_validation::validate_workflow(&wf)
            .expect("aia-pm workflow should pass validation");
    }

    #[test]
    fn test_trae_delegate_workflow_deserialize_and_validate() {
        let yaml = r#"name: trae-delegate
description: "Trae CN delegation sub-loop — new session, send prompt, monitor until done, export session JSON"
globals:
  tools: [shell_exec]
  max_tool_iterations: 5
  timeout_seconds: 900
steps:
  - id: init
    type: initialize
    config:
      goal: >
        Delegate a development task to Trae CN SOLO Coder.
      system_prompt: >
        You are orchestrating a Trae CN delegation.
    transitions:
      - condition: on_complete
        next: new_session

  - id: new_session
    type: agent_turn
    config:
      tools: [shell_exec]
      max_tool_iterations: 3
    transitions:
      - condition: on_complete
        next: type_and_send

  - id: type_and_send
    type: agent_turn
    config:
      tools: [shell_exec]
      max_tool_iterations: 3
    transitions:
      - condition: on_complete
        next: monitor

  - id: monitor
    type: shell_command
    config:
      command: "sh"
      args: ["-c", "echo monitor"]
    transitions:
      - condition: on_success
        next: evaluate
      - condition: on_failure
        next: evaluate

  - id: evaluate
    type: evaluate
    config:
      max_iterations: 30
      goal_check_prompt: >
        Check the monitor output above.
      no_tool_calls: true
    transitions:
      - condition: terminated
        next: export
      - condition: continue
        next: monitor

  - id: export
    type: shell_command
    config:
      command: "sh"
      args: ["-c", "echo export"]
    transitions:
      - condition: on_success
        next: end
      - condition: on_failure
        next: end
"#;
        let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
        assert_eq!(wf.name, "trae-delegate");
        assert!(
            wf.description.as_ref().is_some_and(|d| d.contains("Trae CN")),
            "Description should mention Trae CN"
        );
        assert!(wf.steps.len() >= 6, "Should have at least 6 steps, got {}", wf.steps.len());
        let has_init = wf.steps.iter().any(|s| s.step_type == StepType::Initialize);
        let has_eval = wf.steps.iter().any(|s| s.step_type == StepType::Evaluate);
        let has_shell = wf.steps.iter().any(|s| s.step_type == StepType::ShellCommand);
        let has_agent = wf.steps.iter().any(|s| s.step_type == StepType::AgentTurn);
        assert!(has_init, "Must have initialize step");
        assert!(has_eval, "Must have evaluate step (monitor loop gate)");
        assert!(has_shell, "Must have shell_command step (monitor check)");
        assert!(has_agent, "Must have agent_turn steps (new_session, type_and_send)");
        // Verify monitor→evaluate→monitor loop via shell_command success/failure
        let monitor = wf.steps.iter().find(|s| s.id == "monitor").unwrap();
        assert_eq!(monitor.step_type, StepType::ShellCommand);
        assert!(
            monitor.transitions.iter().any(|t| t.next == "evaluate"),
            "monitor must transition to evaluate on both success and failure"
        );
        // Verify evaluate transitions: terminated→export, continue→monitor
        let evaluate = wf.steps.iter().find(|s| s.id == "evaluate").unwrap();
        assert_eq!(evaluate.step_type, StepType::Evaluate);
        assert!(
            evaluate.transitions.iter().any(|t| t.condition == "terminated" && t.next == "export"),
            "evaluate must transition to export on terminated"
        );
        assert!(
            evaluate.transitions.iter().any(|t| t.condition == "continue" && t.next == "monitor"),
            "evaluate must loop back to monitor on continue"
        );
        crate::workflow_validation::validate_workflow(&wf)
            .expect("trae-delegate workflow should pass validation");
    }

    #[test]
    fn test_active_workflow_construction() {
        let def = WorkflowDefinition {
            name: "test".into(),
            description: None,
            globals: WorkflowGlobals::default(),
            steps: vec![],
        };
        let aw = ActiveWorkflow {
            session_id: SessionId("sess-1".into()),
            definition: def.clone(),
            iteration_count: 0,
            step_outputs: HashMap::new(),
        };
        assert_eq!(aw.session_id, SessionId("sess-1".into()));
        assert_eq!(aw.definition.name, "test");
        assert_eq!(aw.iteration_count, 0);
        assert!(aw.step_outputs.is_empty());
    }

    #[test]
    fn test_workflow_engine_new() {
        let engine = WorkflowEngine::new();
        assert!(engine.active_workflows.is_empty());
    }

    #[test]
    fn test_workflow_engine_default() {
        let engine = WorkflowEngine::default();
        assert!(engine.active_workflows.is_empty());
    }

    #[test]
    fn test_workflow_definition_no_description_is_none() {
        let yaml = r#"
name: test
steps:
  - id: s1
    type: evaluate
"#;
        let wf: WorkflowDefinition = serde_yaml::from_str(yaml).unwrap();
        assert!(wf.description.is_none());
    }

    #[test]
    fn test_evaluate_step_with_terminated_continue() {
        let yaml = r#"
name: loop
steps:
  - id: check
    type: evaluate
    transitions:
      - condition: terminated
        next: end
      - condition: continue
        next: check
"#;
        let wf: WorkflowDefinition = serde_yaml::from_str(yaml).unwrap();
        let check = &wf.steps[0];
        assert_eq!(check.step_type, StepType::Evaluate);
        assert_eq!(check.transitions.len(), 2);
        assert_eq!(check.transitions[0].condition, "terminated");
        assert_eq!(check.transitions[0].next, "end");
        assert_eq!(check.transitions[1].condition, "continue");
        assert_eq!(check.transitions[1].next, "check");
    }

    // -- Phase 2: WorkflowEngine lifecycle + transition evaluation --

    fn make_definition(name: &str) -> WorkflowDefinition {
        WorkflowDefinition {
            name: name.into(),
            description: None,
            globals: WorkflowGlobals::default(),
            steps: vec![Step {
                id: "init".into(),
                step_type: StepType::Initialize,
                config: serde_json::Value::Null,
                transitions: vec![],
            }],
        }
    }

    fn make_output(success: bool, text: &str, data: serde_json::Value) -> StepOutput {
        StepOutput { step_id: "init".into(), success, text: text.into(), data }
    }

    #[test]
    fn test_start_workflow_ok() {
        let mut engine = WorkflowEngine::new();
        let sid = SessionId("s1".into());
        engine.start_workflow(sid.clone(), make_definition("test")).unwrap();
        assert!(engine.get_workflow(&sid).is_some());
        let workflow = engine.get_workflow(&sid).unwrap();
        assert_eq!(workflow.session_id, sid);
        assert_eq!(workflow.definition.name, "test");
        assert_eq!(workflow.iteration_count, 0);
        assert!(workflow.step_outputs.is_empty());
    }

    #[test]
    fn test_start_workflow_duplicate_session() {
        let mut engine = WorkflowEngine::new();
        let sid = SessionId("s1".into());
        engine.start_workflow(sid.clone(), make_definition("test")).unwrap();
        let err = engine.start_workflow(sid.clone(), make_definition("test2")).unwrap_err();
        assert!(matches!(err, WorkflowError::SessionAlreadyActive(_)));
    }

    #[test]
    fn test_get_workflow_not_found() {
        let engine = WorkflowEngine::new();
        assert!(engine.get_workflow(&SessionId("nonexistent".into())).is_none());
    }

    #[test]
    fn test_remove_workflow() {
        let mut engine = WorkflowEngine::new();
        let sid = SessionId("s1".into());
        engine.start_workflow(sid.clone(), make_definition("test")).unwrap();
        let removed = engine.remove_workflow(&sid);
        assert!(removed.is_some());
        assert!(engine.get_workflow(&sid).is_none());
    }

    #[test]
    fn test_remove_workflow_not_found() {
        let mut engine = WorkflowEngine::new();
        assert!(engine.remove_workflow(&SessionId("nope".into())).is_none());
    }

    #[test]
    fn test_workflow_error_display() {
        let e = WorkflowError::SessionAlreadyActive(SessionId("x".into()));
        assert!(e.to_string().contains("session already active"));
        let e = WorkflowError::WorkflowNotFound(SessionId("y".into()));
        assert!(e.to_string().contains("workflow not found"));
        let e = WorkflowError::StepNotFound("z".into());
        assert!(e.to_string().contains("step not found"));
    }

    #[test]
    fn test_evaluate_transitions_on_complete() {
        let rules =
            vec![TransitionRule { condition: "on_complete".into(), next: "next_step".into() }];
        let out = make_output(false, "any text", serde_json::Value::Null);
        assert_eq!(WorkflowEngine::evaluate_transitions(&rules, &out), Some("next_step".into()));
    }

    #[test]
    fn test_evaluate_transitions_on_success() {
        let rules =
            vec![TransitionRule { condition: "on_success".into(), next: "success_step".into() }];
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(true, "ok", serde_json::Value::Null)
            ),
            Some("success_step".into())
        );
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(false, "fail", serde_json::Value::Null)
            ),
            None
        );
    }

    #[test]
    fn test_evaluate_transitions_on_failure() {
        let rules =
            vec![TransitionRule { condition: "on_failure".into(), next: "fallback".into() }];
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(false, "error", serde_json::Value::Null)
            ),
            Some("fallback".into())
        );
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(true, "ok", serde_json::Value::Null)
            ),
            None
        );
    }

    #[test]
    fn test_evaluate_transitions_on_timeout() {
        let rules = vec![TransitionRule { condition: "on_timeout".into(), next: "retry".into() }];
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(false, "connection timeout after 30s", serde_json::Value::Null)
            ),
            Some("retry".into())
        );
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(false, "normal output", serde_json::Value::Null)
            ),
            None
        );
    }

    #[test]
    fn test_evaluate_transitions_terminated() {
        let rules = vec![TransitionRule { condition: "terminated".into(), next: "end".into() }];
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(true, "task complete", serde_json::json!({"goal_met": true}))
            ),
            Some("end".into())
        );
        // "finished" keyword works even without goal_met
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(true, "all tasks finished", serde_json::Value::Null)
            ),
            Some("end".into())
        );
    }

    #[test]
    fn test_evaluate_transitions_continue() {
        let rules = vec![TransitionRule { condition: "continue".into(), next: "loop_step".into() }];
        // "continue" always matches
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(false, "any text", serde_json::Value::Null)
            ),
            Some("loop_step".into())
        );
    }

    #[test]
    fn test_evaluate_transitions_structured_match() {
        let rules =
            vec![TransitionRule { condition: "status == 200".into(), next: "ok_handler".into() }];
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(true, "", serde_json::json!({"status": "200"}))
            ),
            Some("ok_handler".into())
        );
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(true, "", serde_json::json!({"status": "404"}))
            ),
            None
        );
    }

    #[test]
    fn test_evaluate_transitions_structured_match_missing_key() {
        let rules =
            vec![TransitionRule { condition: "missing == value".into(), next: "never".into() }];
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(true, "", serde_json::Value::Null)
            ),
            None
        );
    }

    #[test]
    fn test_evaluate_transitions_regex_match() {
        let rules =
            vec![TransitionRule { condition: "error.*".into(), next: "error_handler".into() }];
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(false, "error: something went wrong", serde_json::Value::Null)
            ),
            Some("error_handler".into())
        );
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(true, "all good", serde_json::Value::Null)
            ),
            None
        );
    }

    #[test]
    fn test_evaluate_transitions_first_match_wins() {
        let rules = vec![
            TransitionRule { condition: "on_success".into(), next: "success".into() },
            TransitionRule { condition: "on_complete".into(), next: "fallback".into() },
        ];
        let out = make_output(true, "done", serde_json::Value::Null);
        assert_eq!(WorkflowEngine::evaluate_transitions(&rules, &out), Some("success".into()));
    }

    #[test]
    fn test_evaluate_transitions_no_match() {
        let rules = vec![TransitionRule { condition: "on_success".into(), next: "success".into() }];
        assert_eq!(
            WorkflowEngine::evaluate_transitions(
                &rules,
                &make_output(false, "failure", serde_json::Value::Null)
            ),
            None
        );
    }

    fn create_test_workflow_yaml(name: &str) -> String {
        format!(
            r#"
name: {}
description: "Test workflow"
steps:
  - id: init
    type: initialize
    config:
      goal: "Test"
    transitions:
      - condition: on_complete
        next: evaluate
  - id: evaluate
    type: evaluate
    config:
      goal_check_prompt: "Is the task complete?"
    transitions:
      - condition: terminated
        next: end
      - condition: continue
        next: init
"#,
            name
        )
    }

    #[test]
    fn test_workflow_loader_default() {
        let loader = WorkflowLoader::default();
        let _ = loader.load_all();
    }

    #[test]
    fn test_load_from_dot_loops() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::create_dir_all(project_dir.join("coding")).unwrap();
        std::fs::write(
            project_dir.join("coding").join("loop.yaml"),
            create_test_workflow_yaml("coding"),
        )
        .unwrap();

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        let result = loader.load("coding");

        assert!(result.is_ok(), "Should load workflow from .drift/loops/<name>/loop.yaml");
        let wf = result.unwrap();
        assert_eq!(wf.name, "coding");
    }

    #[test]
    fn test_load_from_global_drift() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        std::fs::create_dir_all(global_dir.join("research")).unwrap();
        std::fs::write(
            global_dir.join("research").join("loop.yaml"),
            create_test_workflow_yaml("research"),
        )
        .unwrap();

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        let result = loader.load("research");

        assert!(result.is_ok(), "Should fallback to global ~/.drift/loops/<name>/loop.yaml");
        let wf = result.unwrap();
        assert_eq!(wf.name, "research");
    }

    #[test]
    fn test_load_fallback_flat_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(project_dir.join("legacy.yaml"), create_test_workflow_yaml("legacy"))
            .unwrap();

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        let result = loader.load("legacy");

        assert!(result.is_ok(), "Should fallback to flat .yaml file");
        let wf = result.unwrap();
        assert_eq!(wf.name, "legacy");
    }

    #[test]
    fn test_project_overrides_global() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        std::fs::create_dir_all(project_dir.join("shared")).unwrap();
        std::fs::write(
            project_dir.join("shared").join("loop.yaml"),
            create_test_workflow_yaml("project_version"),
        )
        .unwrap();

        std::fs::create_dir_all(global_dir.join("shared")).unwrap();
        std::fs::write(
            global_dir.join("shared").join("loop.yaml"),
            create_test_workflow_yaml("global_version"),
        )
        .unwrap();

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        let result = loader.load("shared");

        assert!(result.is_ok());
        let wf = result.unwrap();
        assert_eq!(wf.name, "project_version", "Project workflow should override global");
    }

    #[test]
    fn test_load_all_merges_both_dirs() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        std::fs::create_dir_all(project_dir.join("coding")).unwrap();
        std::fs::write(
            project_dir.join("coding").join("loop.yaml"),
            create_test_workflow_yaml("coding"),
        )
        .unwrap();

        std::fs::create_dir_all(global_dir.join("research")).unwrap();
        std::fs::write(
            global_dir.join("research").join("loop.yaml"),
            create_test_workflow_yaml("research"),
        )
        .unwrap();

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        let result = loader.load_all();

        assert!(result.is_ok());
        let workflows = result.unwrap();
        assert!(workflows.contains_key("coding"), "Should contain project workflow");
        assert!(workflows.contains_key("research"), "Should contain global workflow");
    }

    #[test]
    fn test_load_workflow_not_found() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        let result = loader.load("nonexistent");

        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("workflow not found"));
    }

    #[test]
    fn test_load_all_empty_directories() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        let result = loader.load_all();

        assert!(result.is_ok(), "load_all() should not panic on empty directories");
        let workflows = result.unwrap();
        assert!(workflows.is_empty(), "Expected empty map for empty directories");
    }

    #[test]
    fn test_project_loops_dir_path() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        assert_eq!(loader.project_loops_dir(), project_dir.as_path());
    }

    #[test]
    fn test_global_loops_dir_path() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        assert_eq!(loader.global_loops_dir(), global_dir.as_path());
    }

    #[test]
    fn test_legacy_fallback_global() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::write(
            global_dir.join("global_legacy.yaml"),
            create_test_workflow_yaml("global_legacy"),
        )
        .unwrap();

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        let result = loader.load("global_legacy");

        assert!(result.is_ok(), "Should fallback to global single file .yaml");
        let wf = result.unwrap();
        assert_eq!(wf.name, "global_legacy");
    }

    #[test]
    fn test_legacy_fallback_global_yml() {
        let temp_dir = tempfile::tempdir().unwrap();
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        std::fs::create_dir_all(&global_dir).unwrap();
        std::fs::write(
            global_dir.join("global_legacy.yml"),
            create_test_workflow_yaml("global_legacy_yml"),
        )
        .unwrap();

        let loader = WorkflowLoader::with_paths(&project_dir, &global_dir);
        let result = loader.load("global_legacy");

        assert!(result.is_ok(), "Should fallback to global single file .yml");
        let wf = result.unwrap();
        assert_eq!(wf.name, "global_legacy_yml");
    }

    #[test]
    fn test_custom_dir_priority() {
        let temp_dir = tempfile::tempdir().unwrap();
        let custom_dir = temp_dir.path().join("custom");
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        std::fs::create_dir_all(custom_dir.join("shared")).unwrap();
        std::fs::write(
            custom_dir.join("shared").join("loop.yaml"),
            create_test_workflow_yaml("custom_version"),
        )
        .unwrap();

        std::fs::create_dir_all(project_dir.join("shared")).unwrap();
        std::fs::write(
            project_dir.join("shared").join("loop.yaml"),
            create_test_workflow_yaml("project_version"),
        )
        .unwrap();

        std::fs::create_dir_all(global_dir.join("shared")).unwrap();
        std::fs::write(
            global_dir.join("shared").join("loop.yaml"),
            create_test_workflow_yaml("global_version"),
        )
        .unwrap();

        let loader = WorkflowLoader::with_all_paths(&custom_dir, &project_dir, &global_dir);
        let result = loader.load("shared");

        assert!(result.is_ok());
        let wf = result.unwrap();
        assert_eq!(wf.name, "custom_version", "Custom workflow should have highest priority");
    }

    #[test]
    fn test_with_custom_dir_constructor() {
        let temp_dir = tempfile::tempdir().unwrap();
        let custom_dir = temp_dir.path().join("custom_workflows");

        let loader = WorkflowLoader::with_custom_dir(&custom_dir);
        assert_eq!(loader.custom_loops_dir(), Some(custom_dir.as_path()));
        assert!(loader.project_loops_dir().ends_with(".drift/loops"));
        assert!(loader.global_loops_dir().ends_with(".drift/loops"));
    }

    #[test]
    fn test_list_shows_source() {
        let temp_dir = tempfile::tempdir().unwrap();
        let custom_dir = temp_dir.path().join("custom");
        let project_dir = temp_dir.path().join(".drift/loops");
        let global_dir = temp_dir.path().join("global_loops");

        std::fs::create_dir_all(custom_dir.join("custom_wf")).unwrap();
        std::fs::write(
            custom_dir.join("custom_wf").join("loop.yaml"),
            create_test_workflow_yaml("custom_wf"),
        )
        .unwrap();

        std::fs::create_dir_all(project_dir.join("project_wf")).unwrap();
        std::fs::write(
            project_dir.join("project_wf").join("loop.yaml"),
            create_test_workflow_yaml("project_wf"),
        )
        .unwrap();

        std::fs::create_dir_all(global_dir.join("global_wf")).unwrap();
        std::fs::write(
            global_dir.join("global_wf").join("loop.yaml"),
            create_test_workflow_yaml("global_wf"),
        )
        .unwrap();

        let loader = WorkflowLoader::with_all_paths(&custom_dir, &project_dir, &global_dir);
        let result = loader.load_all_with_source();

        assert!(result.is_ok());
        let workflows = result.unwrap();

        let custom_wf = workflows.iter().find(|(name, _, _)| name == "custom_wf");
        assert!(custom_wf.is_some());
        assert_eq!(custom_wf.unwrap().2, WorkflowSource::Custom);

        let project_wf = workflows.iter().find(|(name, _, _)| name == "project_wf");
        assert!(project_wf.is_some());
        assert_eq!(project_wf.unwrap().2, WorkflowSource::Project);

        let global_wf = workflows.iter().find(|(name, _, _)| name == "global_wf");
        assert!(global_wf.is_some());
        assert_eq!(global_wf.unwrap().2, WorkflowSource::Global);
    }

    #[test]
    fn test_workflow_source_display() {
        assert_eq!(WorkflowSource::Custom.to_string(), "custom");
        assert_eq!(WorkflowSource::Project.to_string(), "project");
        assert_eq!(WorkflowSource::Global.to_string(), "global");
    }

    #[test]
    fn test_custom_loops_dir_none_by_default() {
        let loader = WorkflowLoader::new();
        assert!(loader.custom_loops_dir().is_none());
    }

    #[test]
    fn test_update_workflow_persists_state() {
        let mut engine = WorkflowEngine::new();
        let sid = SessionId("s1".into());
        engine.start_workflow(sid.clone(), make_definition("test")).unwrap();

        let workflow = engine.get_workflow(&sid).unwrap().clone();
        assert_eq!(workflow.iteration_count, 0);
        assert!(workflow.step_outputs.is_empty());

        let mut updated = workflow.clone();
        updated.iteration_count = 5;
        updated.step_outputs.insert(
            "test_step".into(),
            StepOutput {
                step_id: "test_step".into(),
                success: true,
                text: "done".into(),
                data: serde_json::json!({"key": "value"}),
            },
        );
        engine.update_workflow(&sid, updated);

        let retrieved = engine.get_workflow(&sid).unwrap();
        assert_eq!(retrieved.iteration_count, 5);
        assert_eq!(retrieved.step_outputs.len(), 1);
        assert!(retrieved.step_outputs.contains_key("test_step"));
        assert_eq!(retrieved.step_outputs["test_step"].data["key"], serde_json::json!("value"));
    }

    // ============================================================================
    // Observer tests
    // ============================================================================

    use crate::observers::{StepContext, StepObserver};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    #[derive(Default)]
    struct TestObserver {
        start_calls: AtomicU32,
        end_calls: AtomicU32,
        error_calls: AtomicU32,
        last_duration_ms: Arc<std::sync::Mutex<u64>>,
    }

    impl StepObserver for TestObserver {
        fn on_step_start(&self, _session_id: &SessionId, _step: &Step, _context: &StepContext) {
            self.start_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn on_step_end(
            &self,
            _session_id: &SessionId,
            _step: &Step,
            _output: &StepOutput,
            duration: Duration,
            _context: &StepContext,
        ) {
            self.end_calls.fetch_add(1, Ordering::SeqCst);
            *self.last_duration_ms.lock().unwrap() = duration.as_millis() as u64;
        }

        fn on_step_error(
            &self,
            _session_id: &SessionId,
            _step: &Step,
            _error: &dyn std::fmt::Display,
            duration: Duration,
            _context: &StepContext,
        ) {
            self.error_calls.fetch_add(1, Ordering::SeqCst);
            *self.last_duration_ms.lock().unwrap() = duration.as_millis() as u64;
        }
    }

    struct PanickingObserver {
        should_panic: bool,
        call_count: Arc<AtomicU32>,
    }

    impl StepObserver for PanickingObserver {
        fn on_step_start(&self, _session_id: &SessionId, _step: &Step, _context: &StepContext) {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            if self.should_panic {
                panic!("intentional panic from observer");
            }
        }

        fn on_step_end(
            &self,
            _session_id: &SessionId,
            _step: &Step,
            _output: &StepOutput,
            _duration: Duration,
            _context: &StepContext,
        ) {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            if self.should_panic {
                panic!("intentional panic from observer on_step_end");
            }
        }

        fn on_step_error(
            &self,
            _session_id: &SessionId,
            _step: &Step,
            _error: &dyn std::fmt::Display,
            _duration: Duration,
            _context: &StepContext,
        ) {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            if self.should_panic {
                panic!("intentional panic from observer on_step_error");
            }
        }
    }

    fn make_observer_test_step() -> Step {
        Step {
            id: "observer_test".into(),
            step_type: StepType::AgentTurn,
            config: serde_json::json!({"prompt": "test"}),
            transitions: vec![],
        }
    }

    #[test]
    fn test_register_and_clear_observers() {
        let mut engine = WorkflowEngine::new();
        assert_eq!(engine.observer_count(), 0);

        engine.register_observer(Box::new(TestObserver::default()));
        assert_eq!(engine.observer_count(), 1);

        engine.register_observer(Box::new(TestObserver::default()));
        assert_eq!(engine.observer_count(), 2);

        engine.clear_observers();
        assert_eq!(engine.observer_count(), 0);
    }

    #[tokio::test]
    async fn test_observer_receives_correct_callbacks_on_success() {
        let mut engine = WorkflowEngine::new();
        let observer = Arc::new(TestObserver::default());
        engine.register_observer(Box::new(observer.clone()));

        let session_id = SessionId("test-session".into());
        let step = make_observer_test_step();
        let context = StepContext { iteration_count: 1, total_iterations: 5 };

        let expected_output = StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: "success".into(),
            data: serde_json::json!({}),
        };
        let output_clone = expected_output.clone();

        let result = engine
            .execute_step_with_observers(&session_id, &step, &context, || async move {
                Ok::<_, String>(output_clone)
            })
            .await;

        assert!(result.is_ok());
        assert_eq!(observer.start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(observer.end_calls.load(Ordering::SeqCst), 1);
        assert_eq!(observer.error_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_observer_receives_error_callback_on_failure() {
        let mut engine = WorkflowEngine::new();
        let observer = Arc::new(TestObserver::default());
        engine.register_observer(Box::new(observer.clone()));

        let session_id = SessionId("test-session".into());
        let step = make_observer_test_step();
        let context = StepContext { iteration_count: 0, total_iterations: 0 };

        let result = engine
            .execute_step_with_observers(&session_id, &step, &context, || async move {
                Err::<StepOutput, _>("something went wrong")
            })
            .await;

        assert!(result.is_err());
        assert_eq!(observer.start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(observer.end_calls.load(Ordering::SeqCst), 0);
        assert_eq!(observer.error_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_multiple_observers_all_receive_callbacks() {
        let mut engine = WorkflowEngine::new();
        let observer1 = Arc::new(TestObserver::default());
        let observer2 = Arc::new(TestObserver::default());
        let observer3 = Arc::new(TestObserver::default());

        engine.register_observer(Box::new(observer1.clone()));
        engine.register_observer(Box::new(observer2.clone()));
        engine.register_observer(Box::new(observer3.clone()));

        let session_id = SessionId("test".into());
        let step = make_observer_test_step();
        let context = StepContext { iteration_count: 0, total_iterations: 0 };

        let expected_output = StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: "done".into(),
            data: serde_json::json!({}),
        };
        let output_clone = expected_output.clone();

        engine
            .execute_step_with_observers(&session_id, &step, &context, || async move {
                Ok::<_, String>(output_clone)
            })
            .await
            .unwrap();

        for (i, obs) in [observer1, observer2, observer3].iter().enumerate() {
            assert_eq!(
                obs.start_calls.load(Ordering::SeqCst),
                1,
                "Observer {} should have 1 start call",
                i + 1
            );
            assert_eq!(
                obs.end_calls.load(Ordering::SeqCst),
                1,
                "Observer {} should have 1 end call",
                i + 1
            );
            assert_eq!(
                obs.error_calls.load(Ordering::SeqCst),
                0,
                "Observer {} should have 0 error calls",
                i + 1
            );
        }
    }

    #[tokio::test]
    async fn test_panic_in_one_observer_does_not_affect_others() {
        let mut engine = WorkflowEngine::new();

        let panicking_count = Arc::new(AtomicU32::new(0));
        let normal_count = Arc::new(AtomicU32::new(0));

        let panicking_observer =
            PanickingObserver { should_panic: true, call_count: panicking_count.clone() };

        let normal_observer =
            PanickingObserver { should_panic: false, call_count: normal_count.clone() };

        engine.register_observer(Box::new(panicking_observer));
        engine.register_observer(Box::new(normal_observer));

        let session_id = SessionId("test".into());
        let step = make_observer_test_step();
        let context = StepContext { iteration_count: 0, total_iterations: 0 };

        let expected_output = StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: "done".into(),
            data: serde_json::json!({}),
        };
        let output_clone = expected_output.clone();

        let result = engine
            .execute_step_with_observers(&session_id, &step, &context, || async move {
                Ok::<_, String>(output_clone)
            })
            .await;

        assert!(result.is_ok(), "Step should succeed despite observer panic");
        assert_eq!(
            panicking_count.load(Ordering::SeqCst),
            2,
            "Panicking observer should be called for start and end before panicking"
        );
        assert_eq!(
            normal_count.load(Ordering::SeqCst),
            2,
            "Normal observer should still receive both callbacks"
        );
    }

    #[tokio::test]
    async fn test_panic_isolation_on_error_path() {
        let mut engine = WorkflowEngine::new();

        let panicking_count = Arc::new(AtomicU32::new(0));
        let normal_count = Arc::new(AtomicU32::new(0));

        let panicking_observer =
            PanickingObserver { should_panic: true, call_count: panicking_count.clone() };

        let normal_observer =
            PanickingObserver { should_panic: false, call_count: normal_count.clone() };

        engine.register_observer(Box::new(panicking_observer));
        engine.register_observer(Box::new(normal_observer));

        let session_id = SessionId("test".into());
        let step = make_observer_test_step();
        let context = StepContext { iteration_count: 0, total_iterations: 0 };

        let result = engine
            .execute_step_with_observers(&session_id, &step, &context, || async move {
                Err::<StepOutput, _>("test error")
            })
            .await;

        assert!(result.is_err());
        assert_eq!(
            panicking_count.load(Ordering::SeqCst),
            2,
            "Panicking observer should be called for start and error before panicking"
        );
        assert_eq!(
            normal_count.load(Ordering::SeqCst),
            2,
            "Normal observer should still receive both callbacks"
        );
    }

    #[tokio::test]
    async fn test_duration_is_non_zero_after_sleep() {
        let mut engine = WorkflowEngine::new();
        let observer = Arc::new(TestObserver::default());
        engine.register_observer(Box::new(observer.clone()));

        let session_id = SessionId("test".into());
        let step = make_observer_test_step();
        let context = StepContext { iteration_count: 0, total_iterations: 0 };

        let expected_output = StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: "done".into(),
            data: serde_json::json!({}),
        };
        let output_clone = expected_output.clone();

        engine
            .execute_step_with_observers(&session_id, &step, &context, || async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok::<_, String>(output_clone)
            })
            .await
            .unwrap();

        let duration_ms = *observer.last_duration_ms.lock().unwrap();
        assert!(duration_ms >= 10, "Duration should be at least 10ms, got {}ms", duration_ms);
        assert!(duration_ms > 0, "Duration should be non-zero");
    }

    #[tokio::test]
    async fn test_step_context_passed_correctly() {
        struct ContextCheckingObserver {
            received_context: Arc<std::sync::Mutex<Option<StepContext>>>,
        }

        impl StepObserver for ContextCheckingObserver {
            fn on_step_start(&self, _session_id: &SessionId, _step: &Step, context: &StepContext) {
                *self.received_context.lock().unwrap() = Some(context.clone());
            }
        }

        let mut engine = WorkflowEngine::new();
        let received_context = Arc::new(std::sync::Mutex::new(None));
        engine.register_observer(Box::new(ContextCheckingObserver {
            received_context: received_context.clone(),
        }));

        let session_id = SessionId("test".into());
        let step = make_observer_test_step();
        let expected_context = StepContext { iteration_count: 42, total_iterations: 99 };

        let expected_output = StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: "done".into(),
            data: serde_json::json!({}),
        };
        let output_clone = expected_output.clone();

        engine
            .execute_step_with_observers(&session_id, &step, &expected_context, || async move {
                Ok::<_, String>(output_clone)
            })
            .await
            .unwrap();

        let ctx = received_context.lock().unwrap().take().unwrap();
        assert_eq!(ctx.iteration_count, 42);
        assert_eq!(ctx.total_iterations, 99);
    }

    #[tokio::test]
    async fn test_no_observers_does_not_panic() {
        let engine = WorkflowEngine::new();
        assert_eq!(engine.observer_count(), 0);

        let session_id = SessionId("test".into());
        let step = make_observer_test_step();
        let context = StepContext { iteration_count: 0, total_iterations: 0 };

        let expected_output = StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: "done".into(),
            data: serde_json::json!({}),
        };
        let output_clone = expected_output.clone();

        let result = engine
            .execute_step_with_observers(&session_id, &step, &context, || async move {
                Ok::<_, String>(output_clone)
            })
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_clear_observers_stops_callbacks() {
        let mut engine = WorkflowEngine::new();
        let observer = Arc::new(TestObserver::default());
        engine.register_observer(Box::new(observer.clone()));
        assert_eq!(engine.observer_count(), 1);

        engine.clear_observers();
        assert_eq!(engine.observer_count(), 0);

        let session_id = SessionId("test".into());
        let step = make_observer_test_step();
        let context = StepContext { iteration_count: 0, total_iterations: 0 };

        let expected_output = StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: "done".into(),
            data: serde_json::json!({}),
        };
        let output_clone = expected_output.clone();

        engine
            .execute_step_with_observers(&session_id, &step, &context, || async move {
                Ok::<_, String>(output_clone)
            })
            .await
            .unwrap();

        assert_eq!(observer.start_calls.load(Ordering::SeqCst), 0);
        assert_eq!(observer.end_calls.load(Ordering::SeqCst), 0);
        assert_eq!(observer.error_calls.load(Ordering::SeqCst), 0);
    }
}
