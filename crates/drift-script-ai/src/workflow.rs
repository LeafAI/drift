//! Workflow bindings for Drift Script.
//!
//! Provides script access to workflow definition, loading, and execution.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use drift_core::workflow::{
    Step, StepOutput, StepType, TransitionRule, WorkflowDefinition, WorkflowEngine, WorkflowGlobals,
};
use drift_script::{BindingProvider, Environment};
use drift_script::value::{DriftValue, NativeFn};
use tokio::sync::Mutex;

/// Workflow binding provider that wraps workflow management functionality.
#[derive(Clone)]
pub struct WorkflowBinding {
    engine: Arc<Mutex<WorkflowEngine>>,
    definitions: Arc<Mutex<HashMap<String, WorkflowDefinition>>>,
}

impl WorkflowBinding {
    /// Creates a new WorkflowBinding.
    pub fn new() -> Self {
        Self {
            engine: Arc::new(Mutex::new(WorkflowEngine::new())),
            definitions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Creates a `define` native function that defines a workflow from inline steps.
    fn define_fn(&self) -> NativeFn {
        let definitions = Arc::clone(&self.definitions);
        Arc::new(move |args| {
            let definitions = Arc::clone(&definitions);
            Box::pin(async move {
                let name = args
                    .first()
                    .and_then(|v| extract_string(v))
                    .unwrap_or_default();

                if name.is_empty() {
                    return make_error("Workflow name is required");
                }

                let steps_val = match args.get(1) {
                    Some(DriftValue::Array(arr)) => arr,
                    _ => {
                        return make_error("Workflow steps array is required");
                    }
                };

                let mut steps = Vec::new();
                for step_val in steps_val {
                    match parse_step(step_val) {
                        Ok(step) => steps.push(step),
                        Err(e) => return make_error(&e),
                    }
                }

                if steps.is_empty() {
                    return make_error("Workflow must have at least one step");
                }

                let globals = match args.get(2) {
                    Some(DriftValue::Object(obj)) => parse_globals(obj),
                    _ => WorkflowGlobals::default(),
                };

                let description = args.get(3).and_then(|v| extract_string(v));

                let definition = WorkflowDefinition {
                    name: name.clone(),
                    description,
                    globals,
                    steps,
                };

                let mut defs = definitions.lock().await;
                defs.insert(name.clone(), definition.clone());

                let mut obj = HashMap::new();
                obj.insert(
                    "name".to_string(),
                    DriftValue::String(Arc::new(name)),
                );
                obj.insert(
                    "step_count".to_string(),
                    DriftValue::Number(definition.steps.len() as f64),
                );
                obj.insert("success".to_string(), DriftValue::Bool(true));
                DriftValue::Object(obj)
            })
        })
    }

    /// Creates a `load` native function that loads a workflow from a YAML file.
    fn load_fn(&self) -> NativeFn {
        let definitions = Arc::clone(&self.definitions);
        Arc::new(move |args| {
            let definitions = Arc::clone(&definitions);
            Box::pin(async move {
                let path = args
                    .first()
                    .and_then(|v| extract_string(v))
                    .unwrap_or_default();

                if path.is_empty() {
                    return make_error("YAML file path is required");
                }

                match WorkflowDefinition::from_file(&PathBuf::from(&path)) {
                    Ok(definition) => {
                        let name = definition.name.clone();
                        let mut defs = definitions.lock().await;
                        defs.insert(name.clone(), definition.clone());

                        let mut obj = HashMap::new();
                        obj.insert(
                            "name".to_string(),
                            DriftValue::String(Arc::new(name)),
                        );
                        obj.insert(
                            "path".to_string(),
                            DriftValue::String(Arc::new(path)),
                        );
                        obj.insert(
                            "step_count".to_string(),
                            DriftValue::Number(definition.steps.len() as f64),
                        );
                        obj.insert("success".to_string(), DriftValue::Bool(true));
                        DriftValue::Object(obj)
                    }
                    Err(e) => make_error(&format!("Failed to load workflow: {}", e)),
                }
            })
        })
    }

    /// Creates a `run` native function that executes a workflow.
    fn run_fn(&self) -> NativeFn {
        let definitions = Arc::clone(&self.definitions);
        let engine = Arc::clone(&self.engine);
        Arc::new(move |args| {
            let definitions = Arc::clone(&definitions);
            let engine = Arc::clone(&engine);
            Box::pin(async move {
                let name = args
                    .first()
                    .and_then(|v| extract_string(v))
                    .unwrap_or_default();

                if name.is_empty() {
                    return make_error("Workflow name is required");
                }

                let definition = {
                    let defs = definitions.lock().await;
                    defs.get(&name).cloned()
                };

                let definition = match definition {
                    Some(d) => d,
                    None => {
                        return make_error(&format!("Workflow '{}' not found", name));
                    }
                };

                let input = args.get(1).cloned().unwrap_or(DriftValue::Null);

                let session_id = drift_core::SessionId(format!(
                    "workflow-{}-{}",
                    name,
                    uuid::Uuid::new_v4()
                ));

                let mut engine_lock = engine.lock().await;

                if let Err(e) = engine_lock.start_workflow(session_id.clone(), definition.clone()) {
                    return make_error(&format!("Failed to start workflow: {}", e));
                }

                let mut current_id = definition
                    .steps
                    .first()
                    .map(|s| s.id.clone())
                    .unwrap_or_default();

                let mut final_output = StepOutput {
                    step_id: current_id.clone(),
                    success: true,
                    text: String::new(),
                    data: serde_json::Value::Null,
                };

                const MAX_ITERATIONS: u32 = 100;
                let mut iteration = 0;

                while iteration < MAX_ITERATIONS && !current_id.is_empty() {
                    iteration += 1;

                    let step = match definition.steps.iter().find(|s| s.id == current_id) {
                        Some(s) => s.clone(),
                        None => {
                            return make_error(&format!("Step not found: {}", current_id));
                        }
                    };

                    let step_id = step.id.clone();
                    let output = match execute_step(&step, &input).await {
                        Ok(out) => out,
                        Err(e) => {
                            return make_error(&format!(
                                "Step '{}' failed: {}",
                                step_id, e
                            ));
                        }
                    };

                    if let Some(workflow) = engine_lock.get_workflow(&session_id) {
                        let mut updated = workflow.clone();
                        updated.step_outputs.insert(step_id.clone(), output.clone());
                        if step.step_type == StepType::Evaluate {
                            updated.iteration_count += 1;
                        }
                        engine_lock.update_workflow(&session_id, updated);
                    }

                    final_output = output.clone();

                    let next = WorkflowEngine::evaluate_transitions(&step.transitions, &output);
                    match next {
                        Some(ref n) if n == "end" => break,
                        Some(n) => current_id = n,
                        None => break,
                    }
                }

                if iteration >= MAX_ITERATIONS {
                    return make_error("Workflow exceeded maximum iterations");
                }

                let mut obj = HashMap::new();
                obj.insert("success".to_string(), DriftValue::Bool(final_output.success));
                obj.insert(
                    "text".to_string(),
                    DriftValue::String(Arc::new(final_output.text)),
                );
                obj.insert(
                    "data".to_string(),
                    crate::mcp::json_to_drift_value(&final_output.data),
                );
                obj.insert(
                    "iterations".to_string(),
                    DriftValue::Number(iteration as f64),
                );
                DriftValue::Object(obj)
            })
        })
    }

    /// Creates a `list` native function that lists all defined workflows.
    fn list_fn(&self) -> NativeFn {
        let definitions = Arc::clone(&self.definitions);
        Arc::new(move |_args| {
            let definitions = Arc::clone(&definitions);
            Box::pin(async move {
                let defs = definitions.lock().await;
                let result: Vec<DriftValue> = defs
                    .iter()
                    .map(|(name, def)| {
                        let mut obj = HashMap::new();
                        obj.insert(
                            "name".to_string(),
                            DriftValue::String(Arc::new(name.clone())),
                        );
                        if let Some(desc) = &def.description {
                            obj.insert(
                                "description".to_string(),
                                DriftValue::String(Arc::new(desc.clone())),
                            );
                        }
                        obj.insert(
                            "step_count".to_string(),
                            DriftValue::Number(def.steps.len() as f64),
                        );
                        DriftValue::Object(obj)
                    })
                    .collect();
                DriftValue::Array(result)
            })
        })
    }

    /// Creates a `get` native function that gets a workflow definition by name.
    fn get_fn(&self) -> NativeFn {
        let definitions = Arc::clone(&self.definitions);
        Arc::new(move |args| {
            let definitions = Arc::clone(&definitions);
            Box::pin(async move {
                let name = args
                    .first()
                    .and_then(|v| extract_string(v))
                    .unwrap_or_default();

                if name.is_empty() {
                    return make_error("Workflow name is required");
                }

                let defs = definitions.lock().await;
                match defs.get(&name) {
                    Some(def) => {
                        let mut obj = HashMap::new();
                        obj.insert(
                            "name".to_string(),
                            DriftValue::String(Arc::new(def.name.clone())),
                        );
                        if let Some(desc) = &def.description {
                            obj.insert(
                                "description".to_string(),
                                DriftValue::String(Arc::new(desc.clone())),
                            );
                        }
                        obj.insert(
                            "step_count".to_string(),
                            DriftValue::Number(def.steps.len() as f64),
                        );
                        let steps: Vec<DriftValue> = def
                            .steps
                            .iter()
                            .map(|s| {
                                let mut step_obj = HashMap::new();
                                step_obj.insert(
                                    "id".to_string(),
                                    DriftValue::String(Arc::new(s.id.clone())),
                                );
                                step_obj.insert(
                                    "type".to_string(),
                                    DriftValue::String(Arc::new(format!(
                                        "{:?}",
                                        s.step_type
                                    )
                                    .to_lowercase())),
                                );
                                DriftValue::Object(step_obj)
                            })
                            .collect();
                        obj.insert("steps".to_string(), DriftValue::Array(steps));
                        DriftValue::Object(obj)
                    }
                    None => make_error(&format!("Workflow '{}' not found", name)),
                }
            })
        })
    }
}

impl Default for WorkflowBinding {
    fn default() -> Self {
        Self::new()
    }
}

impl BindingProvider for WorkflowBinding {
    fn name(&self) -> &str {
        "workflow"
    }

    fn inject(&self, env: &Arc<Environment>) {
        let mut workflow_obj = HashMap::new();
        workflow_obj.insert(
            "define".to_string(),
            DriftValue::NativeFunction(self.define_fn()),
        );
        workflow_obj.insert(
            "load".to_string(),
            DriftValue::NativeFunction(self.load_fn()),
        );
        workflow_obj.insert(
            "run".to_string(),
            DriftValue::NativeFunction(self.run_fn()),
        );
        workflow_obj.insert(
            "list".to_string(),
            DriftValue::NativeFunction(self.list_fn()),
        );
        workflow_obj.insert(
            "get".to_string(),
            DriftValue::NativeFunction(self.get_fn()),
        );
        env.define_const("workflow".to_string(), DriftValue::Object(workflow_obj));
    }
}

fn extract_string(v: &DriftValue) -> Option<String> {
    match v {
        DriftValue::String(s) => Some(s.as_ref().clone()),
        _ => None,
    }
}

fn parse_step_type(s: &str) -> Result<StepType, String> {
    match s.to_lowercase().as_str() {
        "initialize" => Ok(StepType::Initialize),
        "agent_turn" | "agentturn" => Ok(StepType::AgentTurn),
        "shell_command" | "shellcommand" => Ok(StepType::ShellCommand),
        "http_call" | "httpcall" => Ok(StepType::HttpCall),
        "mcp_call" | "mcpcall" => Ok(StepType::McpCall),
        "acp_session" | "acpsession" => Ok(StepType::AcpSession),
        "evaluate" => Ok(StepType::Evaluate),
        other => Err(format!("Unknown step type: {}", other)),
    }
}

fn parse_step(val: &DriftValue) -> Result<Step, String> {
    let obj = match val {
        DriftValue::Object(obj) => obj,
        _ => return Err("Step must be an object".to_string()),
    };

    let id = obj
        .get("id")
        .and_then(extract_string)
        .ok_or_else(|| "Step 'id' is required".to_string())?;

    let type_str = obj
        .get("type")
        .and_then(extract_string)
        .ok_or_else(|| "Step 'type' is required".to_string())?;

    let step_type = parse_step_type(&type_str)?;

    let config = obj
        .get("config")
        .map(|v| crate::mcp::drift_value_to_json(v))
        .unwrap_or(serde_json::Value::Object(serde_json::Map::new()));

    let transitions = match obj.get("transitions") {
        Some(DriftValue::Array(arr)) => {
            let mut result = Vec::new();
            for t in arr {
                if let DriftValue::Object(t_obj) = t {
                    let condition = t_obj
                        .get("condition")
                        .and_then(extract_string)
                        .ok_or_else(|| {
                            "Transition 'condition' is required".to_string()
                        })?;
                    let next = t_obj
                        .get("next")
                        .and_then(extract_string)
                        .ok_or_else(|| {
                            "Transition 'next' is required".to_string()
                        })?;
                    result.push(TransitionRule { condition, next });
                }
            }
            result
        }
        _ => Vec::new(),
    };

    Ok(Step {
        id,
        step_type,
        config,
        transitions,
    })
}

fn parse_globals(obj: &HashMap<String, DriftValue>) -> WorkflowGlobals {
    let tools = obj.get("tools").and_then(|v| match v {
        DriftValue::Array(arr) => Some(
            arr.iter()
                .filter_map(extract_string)
                .collect(),
        ),
        _ => None,
    });

    let max_tool_iterations = obj.get("max_tool_iterations").and_then(|v| match v {
        DriftValue::Number(n) => Some(*n as u32),
        _ => None,
    });

    let timeout_seconds = obj.get("timeout_seconds").and_then(|v| match v {
        DriftValue::Number(n) => Some(*n as u64),
        _ => None,
    });

    WorkflowGlobals {
        tools,
        max_tool_iterations,
        timeout_seconds,
    }
}

async fn execute_step(step: &Step, input: &DriftValue) -> Result<StepOutput, String> {
    match step.step_type {
        StepType::Initialize => {
            let goal = step
                .config
                .get("goal")
                .and_then(|v| v.as_str())
                .unwrap_or("Complete the task.");

            Ok(StepOutput {
                step_id: step.id.clone(),
                success: true,
                text: format!("initialized with goal: {}", goal),
                data: serde_json::json!({ "goal": goal }),
            })
        }
        StepType::ShellCommand => {
            let command = step
                .config
                .get("command")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "shell_command requires 'command'".to_string())?;

            let args: Vec<String> = step
                .config
                .get("args")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            let output = tokio::process::Command::new(command)
                .args(&args)
                .output()
                .await
                .map_err(|e| format!("shell command failed: {}", e))?;

            let success = output.status.success();
            let text = String::from_utf8_lossy(if success {
                &output.stdout
            } else {
                &output.stderr
            })
            .into_owned();
            let exit_code = output.status.code().unwrap_or(-1);

            Ok(StepOutput {
                step_id: step.id.clone(),
                success,
                text,
                data: serde_json::json!({ "exit_code": exit_code }),
            })
        }
        StepType::HttpCall => {
            let url = step
                .config
                .get("url")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "http_call requires 'url'".to_string())?;

            let method = step
                .config
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("GET");

            let mut response_text = format!("Mock HTTP {} to {}", method, url);
            if let Some(body) = step.config.get("body") {
                response_text.push_str(&format!(" with body: {}", body));
            }

            Ok(StepOutput {
                step_id: step.id.clone(),
                success: true,
                text: response_text,
                data: serde_json::json!({ "status": 200, "url": url }),
            })
        }
        StepType::AgentTurn | StepType::McpCall | StepType::AcpSession => {
            let description = format!("Step {} executed", step.id);
            Ok(StepOutput {
                step_id: step.id.clone(),
                success: true,
                text: description,
                data: serde_json::json!({ "input": crate::mcp::drift_value_to_json(input) }),
            })
        }
        StepType::Evaluate => {
            let goal_met = step
                .config
                .get("goal_met")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);

            Ok(StepOutput {
                step_id: step.id.clone(),
                success: true,
                text: if goal_met { "YES" } else { "NO" }.to_string(),
                data: serde_json::json!({ "goal_met": goal_met }),
            })
        }
    }
}

fn make_error(message: &str) -> DriftValue {
    let mut obj = HashMap::new();
    obj.insert("success".to_string(), DriftValue::Bool(false));
    obj.insert(
        "error".to_string(),
        DriftValue::String(Arc::new(message.to_string())),
    );
    DriftValue::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_workflow_binding_name() {
        let binding = WorkflowBinding::new();
        assert_eq!(binding.name(), "workflow");
    }

    #[tokio::test]
    async fn test_workflow_inject_creates_binding() {
        let binding = WorkflowBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let workflow = env.get("workflow");
        assert!(workflow.is_some());
        assert!(matches!(workflow.unwrap(), DriftValue::Object(_)));
    }

    #[tokio::test]
    async fn test_workflow_define_simple() {
        let binding = WorkflowBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let define_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("define").cloned(),
            _ => None,
        });

        let mut step_obj = HashMap::new();
        step_obj.insert(
            "id".to_string(),
            DriftValue::String(Arc::new("step1".to_string())),
        );
        step_obj.insert(
            "type".to_string(),
            DriftValue::String(Arc::new("initialize".to_string())),
        );

        let steps = vec![DriftValue::Object(step_obj)];

        if let DriftValue::NativeFunction(f) = define_fn.unwrap() {
            let result = f(vec![
                DriftValue::String(Arc::new("test-workflow".to_string())),
                DriftValue::Array(steps),
            ])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                        assert!(success);
                    }
                    if let DriftValue::Number(count) = obj.get("step_count").unwrap() {
                        assert_eq!(*count, 1.0);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_workflow_define_missing_name() {
        let binding = WorkflowBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let define_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("define").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = define_fn.unwrap() {
            let result = f(vec![]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                        assert!(!success);
                    }
                    assert!(obj.contains_key("error"));
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_workflow_define_missing_steps() {
        let binding = WorkflowBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let define_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("define").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = define_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new(
                "test-workflow".to_string(),
            ))])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                        assert!(!success);
                    }
                    assert!(obj.contains_key("error"));
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_workflow_list_empty() {
        let binding = WorkflowBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let list_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("list").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = list_fn.unwrap() {
            let result = f(vec![]).await;
            match result {
                DriftValue::Array(arr) => {
                    assert_eq!(arr.len(), 0);
                }
                _ => panic!("Expected Array result"),
            }
        }
    }

    #[tokio::test]
    async fn test_workflow_list_after_define() {
        let binding = WorkflowBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let define_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("define").cloned(),
            _ => None,
        });

        let mut step_obj = HashMap::new();
        step_obj.insert(
            "id".to_string(),
            DriftValue::String(Arc::new("step1".to_string())),
        );
        step_obj.insert(
            "type".to_string(),
            DriftValue::String(Arc::new("initialize".to_string())),
        );

        if let DriftValue::NativeFunction(f) = define_fn.unwrap() {
            f(vec![
                DriftValue::String(Arc::new("test-workflow".to_string())),
                DriftValue::Array(vec![DriftValue::Object(step_obj)]),
            ])
            .await;
        }

        let list_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("list").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = list_fn.unwrap() {
            let result = f(vec![]).await;
            match result {
                DriftValue::Array(arr) => {
                    assert_eq!(arr.len(), 1);
                }
                _ => panic!("Expected Array result"),
            }
        }
    }

    #[tokio::test]
    async fn test_workflow_run_simple() {
        let binding = WorkflowBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let define_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("define").cloned(),
            _ => None,
        });

        let mut step_obj = HashMap::new();
        step_obj.insert(
            "id".to_string(),
            DriftValue::String(Arc::new("init".to_string())),
        );
        step_obj.insert(
            "type".to_string(),
            DriftValue::String(Arc::new("initialize".to_string())),
        );
        let mut config = HashMap::new();
        config.insert(
            "goal".to_string(),
            DriftValue::String(Arc::new("Test goal".to_string())),
        );
        step_obj.insert("config".to_string(), DriftValue::Object(config));

        let mut transition = HashMap::new();
        transition.insert(
            "condition".to_string(),
            DriftValue::String(Arc::new("on_success".to_string())),
        );
        transition.insert(
            "next".to_string(),
            DriftValue::String(Arc::new("end".to_string())),
        );
        step_obj.insert(
            "transitions".to_string(),
            DriftValue::Array(vec![DriftValue::Object(transition)]),
        );

        if let DriftValue::NativeFunction(f) = define_fn.unwrap() {
            f(vec![
                DriftValue::String(Arc::new("simple-workflow".to_string())),
                DriftValue::Array(vec![DriftValue::Object(step_obj)]),
            ])
            .await;
        }

        let run_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("run").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = run_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new(
                "simple-workflow".to_string(),
            ))])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                        assert!(success);
                    }
                    assert!(obj.contains_key("text"));
                    assert!(obj.contains_key("iterations"));
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_workflow_run_nonexistent() {
        let binding = WorkflowBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let run_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("run").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = run_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new(
                "nonexistent".to_string(),
            ))])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                        assert!(!success);
                    }
                    assert!(obj.contains_key("error"));
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_workflow_get() {
        let binding = WorkflowBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let define_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("define").cloned(),
            _ => None,
        });

        let mut step_obj = HashMap::new();
        step_obj.insert(
            "id".to_string(),
            DriftValue::String(Arc::new("step1".to_string())),
        );
        step_obj.insert(
            "type".to_string(),
            DriftValue::String(Arc::new("initialize".to_string())),
        );

        if let DriftValue::NativeFunction(f) = define_fn.unwrap() {
            f(vec![
                DriftValue::String(Arc::new("get-test".to_string())),
                DriftValue::Array(vec![DriftValue::Object(step_obj)]),
            ])
            .await;
        }

        let get_fn = env.get("workflow").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("get").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = get_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new(
                "get-test".to_string(),
            ))])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    assert!(obj.contains_key("name"));
                    assert!(obj.contains_key("steps"));
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[test]
    fn test_parse_step_type_valid() {
        assert!(matches!(
            parse_step_type("initialize"),
            Ok(StepType::Initialize)
        ));
        assert!(matches!(
            parse_step_type("agent_turn"),
            Ok(StepType::AgentTurn)
        ));
        assert!(matches!(
            parse_step_type("evaluate"),
            Ok(StepType::Evaluate)
        ));
    }

    #[test]
    fn test_parse_step_type_invalid() {
        assert!(parse_step_type("invalid").is_err());
    }

    #[test]
    fn test_workflow_default_implementation() {
        let binding = WorkflowBinding::default();
        assert_eq!(binding.name(), "workflow");
    }
}
