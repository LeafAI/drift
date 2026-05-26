//! Workflow definition validation.
//!
//! Validates workflow definitions to ensure they are structurally sound
//! before execution, catching common errors early.

use std::collections::HashSet;
use std::fmt;

use crate::workflow::{StepType, WorkflowDefinition};

/// An error found during workflow validation.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidationError {
    pub message: String,
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for ValidationError {}

/// Validate a workflow definition, collecting all errors and returning them together.
pub fn validate_workflow(workflow: &WorkflowDefinition) -> Result<(), Vec<ValidationError>> {
    let mut errors = Vec::new();

    if workflow.steps.is_empty() {
        errors.push(ValidationError {
            message: "workflow must have at least one step".to_string(),
        });
        return Err(errors);
    }

    validate_required_step_types(workflow, &mut errors);
    validate_step_ids(workflow, &mut errors);
    validate_transitions(workflow, &mut errors);
    validate_step_configs(workflow, &mut errors);

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn validate_required_step_types(workflow: &WorkflowDefinition, errors: &mut Vec<ValidationError>) {
    let has_initialize = workflow
        .steps
        .iter()
        .any(|s| matches!(s.step_type, StepType::Initialize));
    let has_evaluate = workflow
        .steps
        .iter()
        .any(|s| matches!(s.step_type, StepType::Evaluate));

    if !has_initialize {
        errors.push(ValidationError {
            message: "workflow must contain at least one 'initialize' step".to_string(),
        });
    }

    if !has_evaluate {
        errors.push(ValidationError {
            message: "workflow must contain at least one 'evaluate' step".to_string(),
        });
    }
}

fn validate_step_ids(workflow: &WorkflowDefinition, errors: &mut Vec<ValidationError>) {
    let mut seen_ids = HashSet::new();

    for step in &workflow.steps {
        if step.id.is_empty() {
            errors.push(ValidationError {
                message: "step id must not be empty".to_string(),
            });
            continue;
        }

        if !seen_ids.insert(&step.id) {
            errors.push(ValidationError {
                message: format!("duplicate step id: '{}'", step.id),
            });
        }
    }
}

fn validate_transitions(workflow: &WorkflowDefinition, errors: &mut Vec<ValidationError>) {
    let step_ids: HashSet<&str> = workflow.steps.iter().map(|s| s.id.as_str()).collect();

    for step in &workflow.steps {
        for transition in &step.transitions {
            let next = transition.next.as_str();
            if next != "end" && !step_ids.contains(next) {
                errors.push(ValidationError {
                    message: format!(
                        "step '{}' has dangling transition to '{}' - target step does not exist",
                        step.id, next
                    ),
                });
            }
        }
    }
}

fn validate_step_configs(workflow: &WorkflowDefinition, errors: &mut Vec<ValidationError>) {
    for step in &workflow.steps {
        match step.step_type {
            StepType::ShellCommand if step.config.get("command").is_none() => {
                errors.push(ValidationError {
                    message: format!(
                        "step '{}' (shell_command) is missing required 'command' in config",
                        step.id
                    ),
                });
            }
            StepType::HttpCall if step.config.get("url").is_none() => {
                errors.push(ValidationError {
                    message: format!(
                        "step '{}' (http_call) is missing required 'url' in config",
                        step.id
                    ),
                });
            }
            StepType::McpCall if step.config.get("tool_name").is_none() => {
                errors.push(ValidationError {
                    message: format!(
                        "step '{}' (mcp_call) is missing required 'tool_name' in config",
                        step.id
                    ),
                });
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::{Step, TransitionRule, WorkflowGlobals};

    fn make_workflow(steps: Vec<Step>) -> WorkflowDefinition {
        WorkflowDefinition {
            name: "test".into(),
            description: None,
            globals: WorkflowGlobals::default(),
            steps,
        }
    }

    fn make_step(id: &str, step_type: StepType, config: serde_json::Value) -> Step {
        Step {
            id: id.into(),
            step_type,
            config,
            transitions: Vec::new(),
        }
    }

    fn make_step_with_transitions(
        id: &str,
        step_type: StepType,
        config: serde_json::Value,
        transitions: Vec<TransitionRule>,
    ) -> Step {
        Step {
            id: id.into(),
            step_type,
            config,
            transitions,
        }
    }

    #[test]
    fn test_valid_workflow_passes() {
        let workflow = make_workflow(vec![
            make_step("init", StepType::Initialize, serde_json::json!({})),
            make_step("check", StepType::Evaluate, serde_json::json!({})),
        ]);
        assert!(validate_workflow(&workflow).is_ok());
    }

    #[test]
    fn test_empty_steps() {
        let workflow = make_workflow(vec![]);
        let result = validate_workflow(&workflow);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert_eq!(errors.len(), 1);
        assert!(errors[0].message.contains("at least one step"));
    }

    #[test]
    fn test_missing_initialize() {
        let workflow = make_workflow(vec![make_step(
            "check",
            StepType::Evaluate,
            serde_json::json!({}),
        )]);
        let result = validate_workflow(&workflow);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| e.message.contains("'initialize' step")));
    }

    #[test]
    fn test_missing_evaluate() {
        let workflow = make_workflow(vec![make_step(
            "init",
            StepType::Initialize,
            serde_json::json!({}),
        )]);
        let result = validate_workflow(&workflow);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| e.message.contains("'evaluate' step")));
    }

    #[test]
    fn test_empty_step_id() {
        let workflow = make_workflow(vec![
            make_step("", StepType::Initialize, serde_json::json!({})),
            make_step("check", StepType::Evaluate, serde_json::json!({})),
        ]);
        let result = validate_workflow(&workflow);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.message.contains("must not be empty")));
    }

    #[test]
    fn test_duplicate_step_id() {
        let workflow = make_workflow(vec![
            make_step("dup", StepType::Initialize, serde_json::json!({})),
            make_step("dup", StepType::Evaluate, serde_json::json!({})),
        ]);
        let result = validate_workflow(&workflow);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.message.contains("duplicate step id")));
    }

    #[test]
    fn test_dangling_transition() {
        let workflow = make_workflow(vec![
            make_step_with_transitions(
                "init",
                StepType::Initialize,
                serde_json::json!({}),
                vec![TransitionRule {
                    condition: "on_complete".into(),
                    next: "nonexistent".into(),
                }],
            ),
            make_step("check", StepType::Evaluate, serde_json::json!({})),
        ]);
        let result = validate_workflow(&workflow);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.iter().any(|e| e.message.contains("dangling transition")));
    }

    #[test]
    fn test_transition_to_end_is_valid() {
        let workflow = make_workflow(vec![
            make_step_with_transitions(
                "init",
                StepType::Initialize,
                serde_json::json!({}),
                vec![TransitionRule {
                    condition: "on_complete".into(),
                    next: "end".into(),
                }],
            ),
            make_step("check", StepType::Evaluate, serde_json::json!({})),
        ]);
        assert!(validate_workflow(&workflow).is_ok());
    }

    #[test]
    fn test_shell_command_missing_command() {
        let workflow = make_workflow(vec![
            make_step("init", StepType::Initialize, serde_json::json!({})),
            make_step("shell", StepType::ShellCommand, serde_json::json!({})),
            make_step("check", StepType::Evaluate, serde_json::json!({})),
        ]);
        let result = validate_workflow(&workflow);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| e.message.contains("missing required 'command'")));
    }

    #[test]
    fn test_http_call_missing_url() {
        let workflow = make_workflow(vec![
            make_step("init", StepType::Initialize, serde_json::json!({})),
            make_step("http", StepType::HttpCall, serde_json::json!({})),
            make_step("check", StepType::Evaluate, serde_json::json!({})),
        ]);
        let result = validate_workflow(&workflow);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| e.message.contains("missing required 'url'")));
    }

    #[test]
    fn test_mcp_call_missing_tool_name() {
        let workflow = make_workflow(vec![
            make_step("init", StepType::Initialize, serde_json::json!({})),
            make_step("mcp", StepType::McpCall, serde_json::json!({})),
            make_step("check", StepType::Evaluate, serde_json::json!({})),
        ]);
        let result = validate_workflow(&workflow);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors
            .iter()
            .any(|e| e.message.contains("missing required 'tool_name'")));
    }

    #[test]
    fn test_multiple_errors_reported_together() {
        let workflow = make_workflow(vec![
            make_step("", StepType::ShellCommand, serde_json::json!({})),
            make_step_with_transitions(
                "dup",
                StepType::ShellCommand,
                serde_json::json!({}),
                vec![TransitionRule {
                    condition: "on_complete".into(),
                    next: "nowhere".into(),
                }],
            ),
            make_step("dup", StepType::ShellCommand, serde_json::json!({})),
        ]);
        let result = validate_workflow(&workflow);
        assert!(result.is_err());
        let errors = result.unwrap_err();
        assert!(errors.len() >= 5, "Expected at least 5 errors, got {}", errors.len());
        assert!(errors
            .iter()
            .any(|e| e.message.contains("'initialize' step")));
        assert!(errors
            .iter()
            .any(|e| e.message.contains("'evaluate' step")));
        assert!(errors.iter().any(|e| e.message.contains("must not be empty")));
        assert!(errors.iter().any(|e| e.message.contains("duplicate step id")));
        assert!(errors.iter().any(|e| e.message.contains("dangling transition")));
    }

    #[test]
    fn test_validation_error_display() {
        let err = ValidationError {
            message: "test error message".to_string(),
        };
        assert_eq!(err.to_string(), "test error message");
    }
}
