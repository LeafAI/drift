//! Integration tests for the workflow engine.
//!
//! These tests verify end-to-end workflow execution, observer hook integration,
//! and permission enforcement within the workflow system.

use drift_core::observers::{StepContext, StepObserver};
use drift_core::permissions::{Permission, PermissionError, PermissionSet};
use drift_core::workflow::{
    Step, StepOutput, StepType, TransitionRule, WorkflowDefinition, WorkflowEngine, WorkflowGlobals,
};
use drift_core::{SessionId, SessionManager};
use serde_json::json;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use tempfile::TempDir;

// ============================================================================
// Test 1: Complete Workflow Execution
// ============================================================================

/// Creates a test workflow YAML content with initialize -> shell_command -> agent_turn steps.
fn create_test_workflow_yaml() -> String {
    r#"
name: integration-test-workflow
description: "Integration test workflow with initialize -> shell_command -> agent_turn"
globals:
  max_tool_iterations: 3
  timeout_seconds: 60
steps:
  - id: initialize
    type: initialize
    config:
      goal: "Test the complete workflow execution"
      system_prompt: "You are a helpful test assistant."
    transitions:
      - condition: on_complete
        next: shell_command

  - id: shell_command
    type: shell_command
    config:
      command: echo
      args: ["Hello, World!"]
    transitions:
      - condition: on_success
        next: final_step
      - condition: on_failure
        next: end

  - id: final_step
    type: agent_turn
    config:
      max_tool_iterations: 1
    transitions:
      - condition: on_complete
        next: end
"#
    .to_string()
}

#[tokio::test]
async fn test_complete_workflow_execution_from_yaml_file() {
    let temp_dir = TempDir::new().expect("Failed to create temp directory");
    let workflow_path = temp_dir.path().join("test_workflow.yaml");

    std::fs::write(&workflow_path, create_test_workflow_yaml())
        .expect("Failed to write workflow file");

    let workflow = WorkflowDefinition::from_file(&workflow_path)
        .expect("Failed to load workflow from YAML file");

    assert_eq!(workflow.name, "integration-test-workflow");
    assert_eq!(workflow.steps.len(), 3);
    assert_eq!(workflow.globals.max_tool_iterations, Some(3));
    assert_eq!(workflow.globals.timeout_seconds, Some(60));

    let init_step = &workflow.steps[0];
    assert_eq!(init_step.id, "initialize");
    assert_eq!(init_step.step_type, StepType::Initialize);
    assert_eq!(init_step.transitions.len(), 1);
    assert_eq!(init_step.transitions[0].condition, "on_complete");
    assert_eq!(init_step.transitions[0].next, "shell_command");

    let shell_step = &workflow.steps[1];
    assert_eq!(shell_step.id, "shell_command");
    assert_eq!(shell_step.step_type, StepType::ShellCommand);
    assert_eq!(shell_step.config["command"], "echo");
    assert_eq!(shell_step.config["args"], json!(["Hello, World!"]));
    assert_eq!(shell_step.transitions.len(), 2);

    let agent_step = &workflow.steps[2];
    assert_eq!(agent_step.id, "final_step");
    assert_eq!(agent_step.step_type, StepType::AgentTurn);

    let mut engine = WorkflowEngine::new();
    let session_id = SessionId("test-session-001".to_string());

    engine.start_workflow(session_id.clone(), workflow.clone()).expect("Failed to start workflow");

    let active_workflow = engine.get_workflow(&session_id).expect("Workflow should be active");
    assert_eq!(active_workflow.definition.name, "integration-test-workflow");
    assert_eq!(active_workflow.iteration_count, 0);
    assert!(active_workflow.step_outputs.is_empty());

    let removed = engine.remove_workflow(&session_id);
    assert!(removed.is_some());
    assert!(engine.get_workflow(&session_id).is_none());
}

#[tokio::test]
async fn test_workflow_step_execution_with_transitions() {
    let workflow = WorkflowDefinition {
        name: "transition-test".to_string(),
        description: Some("Test transition evaluation".to_string()),
        globals: WorkflowGlobals::default(),
        steps: vec![
            Step {
                id: "step1".to_string(),
                step_type: StepType::Initialize,
                config: json!({"goal": "test"}),
                transitions: vec![TransitionRule {
                    condition: "on_complete".to_string(),
                    next: "step2".to_string(),
                }],
            },
            Step {
                id: "step2".to_string(),
                step_type: StepType::ShellCommand,
                config: json!({"command": "true"}),
                transitions: vec![TransitionRule {
                    condition: "on_success".to_string(),
                    next: "end".to_string(),
                }],
            },
        ],
    };

    let mut engine = WorkflowEngine::new();
    let session_id = SessionId("transition-test-session".to_string());

    engine.start_workflow(session_id.clone(), workflow.clone()).expect("Failed to start workflow");

    let step1_output = StepOutput {
        step_id: "step1".to_string(),
        success: true,
        text: "initialized".to_string(),
        data: json!({}),
    };

    let next_step =
        WorkflowEngine::evaluate_transitions(&workflow.steps[0].transitions, &step1_output);
    assert_eq!(next_step, Some("step2".to_string()));

    let step2_output = StepOutput {
        step_id: "step2".to_string(),
        success: true,
        text: "command executed".to_string(),
        data: json!({"exit_code": 0}),
    };

    let next_step =
        WorkflowEngine::evaluate_transitions(&workflow.steps[1].transitions, &step2_output);
    assert_eq!(next_step, Some("end".to_string()));
}

#[tokio::test]
async fn test_workflow_yaml_roundtrip() {
    let temp_dir = TempDir::new().unwrap();
    let workflow_path = temp_dir.path().join("roundtrip.yaml");

    let original = WorkflowDefinition {
        name: "roundtrip-test".to_string(),
        description: Some("Test YAML serialization roundtrip".to_string()),
        globals: WorkflowGlobals {
            tools: Some(vec!["file_read".to_string(), "file_write".to_string()]),
            max_tool_iterations: Some(5),
            timeout_seconds: Some(300),
        },
        steps: vec![Step {
            id: "init".to_string(),
            step_type: StepType::Initialize,
            config: json!({"goal": "Roundtrip test"}),
            transitions: vec![TransitionRule {
                condition: "on_complete".to_string(),
                next: "end".to_string(),
            }],
        }],
    };

    let yaml_str = serde_yaml::to_string(&original).expect("Failed to serialize to YAML");
    std::fs::write(&workflow_path, yaml_str).expect("Failed to write YAML file");

    let loaded =
        WorkflowDefinition::from_file(&workflow_path).expect("Failed to load workflow from file");

    assert_eq!(loaded.name, original.name);
    assert_eq!(loaded.description, original.description);
    assert_eq!(loaded.globals.tools, original.globals.tools);
    assert_eq!(loaded.globals.max_tool_iterations, original.globals.max_tool_iterations);
    assert_eq!(loaded.steps.len(), original.steps.len());
    assert_eq!(loaded.steps[0].id, original.steps[0].id);
    assert_eq!(loaded.steps[0].step_type, original.steps[0].step_type);
}

// ============================================================================
// Test 2: Observer Hook Integration
// ============================================================================

#[derive(Clone, Default)]
struct RecordingObserver {
    start_calls: Arc<AtomicU32>,
    end_calls: Arc<AtomicU32>,
    error_calls: Arc<AtomicU32>,
    call_order: Arc<std::sync::Mutex<Vec<String>>>,
}

impl RecordingObserver {
    fn new() -> Self {
        Self::default()
    }

    fn start_count(&self) -> u32 {
        self.start_calls.load(Ordering::SeqCst)
    }

    fn end_count(&self) -> u32 {
        self.end_calls.load(Ordering::SeqCst)
    }

    fn error_count(&self) -> u32 {
        self.error_calls.load(Ordering::SeqCst)
    }

    fn call_order(&self) -> Vec<String> {
        self.call_order.lock().unwrap().clone()
    }
}

impl StepObserver for RecordingObserver {
    fn on_step_start(&self, _session_id: &SessionId, step: &Step, _context: &StepContext) {
        self.start_calls.fetch_add(1, Ordering::SeqCst);
        self.call_order.lock().unwrap().push(format!("start:{}", step.id));
    }

    fn on_step_end(
        &self,
        _session_id: &SessionId,
        step: &Step,
        _output: &StepOutput,
        _duration: Duration,
        _context: &StepContext,
    ) {
        self.end_calls.fetch_add(1, Ordering::SeqCst);
        self.call_order.lock().unwrap().push(format!("end:{}", step.id));
    }

    fn on_step_error(
        &self,
        _session_id: &SessionId,
        step: &Step,
        _error: &dyn std::fmt::Display,
        _duration: Duration,
        _context: &StepContext,
    ) {
        self.error_calls.fetch_add(1, Ordering::SeqCst);
        self.call_order.lock().unwrap().push(format!("error:{}", step.id));
    }
}

struct PanickingObserver {
    call_count: Arc<AtomicU32>,
}

impl PanickingObserver {
    fn new() -> Self {
        Self { call_count: Arc::new(AtomicU32::new(0)) }
    }
}

impl StepObserver for PanickingObserver {
    fn on_step_start(&self, _session_id: &SessionId, _step: &Step, _context: &StepContext) {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        panic!("Intentional panic from test observer");
    }
}

fn make_test_step(id: &str, step_type: StepType) -> Step {
    Step { id: id.to_string(), step_type, config: json!({}), transitions: vec![] }
}

#[tokio::test]
async fn test_observer_receives_lifecycle_callbacks() {
    let mut engine = WorkflowEngine::new();
    let observer = Arc::new(RecordingObserver::new());

    engine.register_observer(Box::new(observer.clone()));
    assert_eq!(engine.observer_count(), 1);

    let session_id = SessionId("observer-test".to_string());
    let workflow = WorkflowDefinition {
        name: "observer-test".to_string(),
        description: None,
        globals: WorkflowGlobals::default(),
        steps: vec![make_test_step("test_step", StepType::AgentTurn)],
    };

    engine.start_workflow(session_id.clone(), workflow).unwrap();

    let test_step = make_test_step("test_step", StepType::AgentTurn);
    let context = StepContext { iteration_count: 0, total_iterations: 0 };

    let result = engine
        .execute_step_with_observers(&session_id, &test_step, &context, || async {
            Ok::<_, String>(StepOutput {
                step_id: "test_step".to_string(),
                success: true,
                text: "done".to_string(),
                data: json!({}),
            })
        })
        .await;

    assert!(result.is_ok());
    assert_eq!(observer.start_count(), 1);
    assert_eq!(observer.end_count(), 1);
    assert_eq!(observer.error_count(), 0);

    let order = observer.call_order();
    assert_eq!(order, vec!["start:test_step", "end:test_step"]);
}

#[tokio::test]
async fn test_observer_receives_error_callback() {
    let mut engine = WorkflowEngine::new();
    let observer = Arc::new(RecordingObserver::new());

    engine.register_observer(Box::new(observer.clone()));

    let session_id = SessionId("error-test".to_string());
    let workflow = WorkflowDefinition {
        name: "error-test".to_string(),
        description: None,
        globals: WorkflowGlobals::default(),
        steps: vec![make_test_step("error_step", StepType::ShellCommand)],
    };

    engine.start_workflow(session_id.clone(), workflow).unwrap();

    let test_step = make_test_step("error_step", StepType::ShellCommand);
    let context = StepContext { iteration_count: 0, total_iterations: 0 };

    let result = engine
        .execute_step_with_observers(&session_id, &test_step, &context, || async {
            Err::<StepOutput, _>("simulated step failure")
        })
        .await;

    assert!(result.is_err());
    assert_eq!(observer.start_count(), 1);
    assert_eq!(observer.end_count(), 0);
    assert_eq!(observer.error_count(), 1);

    let order = observer.call_order();
    assert_eq!(order, vec!["start:error_step", "error:error_step"]);
}

#[tokio::test]
async fn test_observer_panic_isolation() {
    let mut engine = WorkflowEngine::new();

    let panicking_observer = PanickingObserver::new();
    let panicking_count = panicking_observer.call_count.clone();
    engine.register_observer(Box::new(panicking_observer));

    let normal_observer = Arc::new(RecordingObserver::new());
    engine.register_observer(Box::new(normal_observer.clone()));

    assert_eq!(engine.observer_count(), 2);

    let session_id = SessionId("panic-test".to_string());
    let workflow = WorkflowDefinition {
        name: "panic-test".to_string(),
        description: None,
        globals: WorkflowGlobals::default(),
        steps: vec![make_test_step("step1", StepType::Initialize)],
    };

    engine.start_workflow(session_id.clone(), workflow).unwrap();

    let test_step = make_test_step("step1", StepType::Initialize);
    let context = StepContext { iteration_count: 0, total_iterations: 0 };

    let result = engine
        .execute_step_with_observers(&session_id, &test_step, &context, || async {
            Ok::<_, String>(StepOutput {
                step_id: "step1".to_string(),
                success: true,
                text: "done".to_string(),
                data: json!({}),
            })
        })
        .await;

    assert!(result.is_ok(), "Step execution should succeed despite observer panic");
    assert_eq!(
        panicking_count.load(Ordering::SeqCst),
        1,
        "Panicking observer should have been called"
    );
    assert_eq!(
        normal_observer.start_count(),
        1,
        "Normal observer should still receive start callback"
    );
    assert_eq!(normal_observer.end_count(), 1, "Normal observer should still receive end callback");
}

#[tokio::test]
async fn test_multiple_observers_call_order() {
    let mut engine = WorkflowEngine::new();

    let observer1 = Arc::new(RecordingObserver::new());
    let observer2 = Arc::new(RecordingObserver::new());
    let observer3 = Arc::new(RecordingObserver::new());

    engine.register_observer(Box::new(observer1.clone()));
    engine.register_observer(Box::new(observer2.clone()));
    engine.register_observer(Box::new(observer3.clone()));

    let session_id = SessionId("multi-observer-test".to_string());
    let workflow = WorkflowDefinition {
        name: "multi-observer-test".to_string(),
        description: None,
        globals: WorkflowGlobals::default(),
        steps: vec![make_test_step("step_a", StepType::AgentTurn)],
    };

    engine.start_workflow(session_id.clone(), workflow).unwrap();

    let test_step = make_test_step("step_a", StepType::AgentTurn);
    let context = StepContext { iteration_count: 0, total_iterations: 0 };

    engine
        .execute_step_with_observers(&session_id, &test_step, &context, || async {
            Ok::<_, String>(StepOutput {
                step_id: "step_a".to_string(),
                success: true,
                text: "done".to_string(),
                data: json!({}),
            })
        })
        .await
        .unwrap();

    assert_eq!(observer1.start_count(), 1);
    assert_eq!(observer2.start_count(), 1);
    assert_eq!(observer3.start_count(), 1);

    assert_eq!(observer1.end_count(), 1);
    assert_eq!(observer2.end_count(), 1);
    assert_eq!(observer3.end_count(), 1);
}

#[tokio::test]
async fn test_clear_observers() {
    let mut engine = WorkflowEngine::new();

    engine.register_observer(Box::new(RecordingObserver::new()));
    engine.register_observer(Box::new(RecordingObserver::new()));
    assert_eq!(engine.observer_count(), 2);

    engine.clear_observers();
    assert_eq!(engine.observer_count(), 0);
}

// ============================================================================
// Test 3: Permission Enforcement
// ============================================================================

fn check_permission(set: &PermissionSet, perm: &Permission) -> Result<(), PermissionError> {
    set.check(perm)
}

#[test]
fn test_permission_set_allows_authorized_operations() {
    let mut permissions = PermissionSet::new();
    permissions.allow("fs:read:/tmp/*");
    permissions.allow("shell:exec:echo");
    permissions.allow("shell:exec:ls");
    permissions.allow("llm:chat");

    assert!(
        check_permission(&permissions, &Permission::FsRead("/tmp/test.txt".to_string())).is_ok()
    );
    assert!(
        check_permission(&permissions, &Permission::FsRead("/tmp/subdir/file".to_string())).is_ok()
    );
    assert!(check_permission(&permissions, &Permission::ShellExec("echo".to_string())).is_ok());
    assert!(check_permission(&permissions, &Permission::ShellExec("ls".to_string())).is_ok());
    assert!(check_permission(&permissions, &Permission::LlmChat).is_ok());
}

#[test]
fn test_permission_set_denies_unauthorized_operations() {
    let mut permissions = PermissionSet::new();
    permissions.allow("fs:read:/tmp/*");
    permissions.allow("shell:exec:echo");

    assert!(
        check_permission(&permissions, &Permission::FsRead("/etc/passwd".to_string())).is_err()
    );
    assert!(check_permission(&permissions, &Permission::FsWrite("/tmp/file".to_string())).is_err());
    assert!(check_permission(&permissions, &Permission::ShellExec("rm".to_string())).is_err());
    assert!(
        check_permission(&permissions, &Permission::ShellExec("rm -rf /".to_string())).is_err()
    );
    assert!(
        check_permission(&permissions, &Permission::HttpFetch("https://example.com".to_string()))
            .is_err()
    );
    assert!(check_permission(&permissions, &Permission::AcpCreate).is_err());
}

#[test]
fn test_permission_deny_pattern_overrides_allow() {
    let mut permissions = PermissionSet::new();
    permissions.allow("fs:read:*");
    permissions.deny("fs:read:/secret/*");

    assert!(check_permission(&permissions, &Permission::FsRead("/tmp/file".to_string())).is_ok());
    assert!(
        check_permission(&permissions, &Permission::FsRead("/public/file".to_string())).is_ok()
    );
    assert!(
        check_permission(&permissions, &Permission::FsRead("/secret/data".to_string())).is_err()
    );
    assert!(
        check_permission(&permissions, &Permission::FsRead("/secret/subdir/file".to_string()))
            .is_err()
    );
}

#[test]
fn test_permission_wildcard_patterns() {
    let mut permissions = PermissionSet::new();
    permissions.allow("shell:exec:git*");
    permissions.allow("http:fetch:https://*");

    assert!(check_permission(&permissions, &Permission::ShellExec("git".to_string())).is_ok());
    assert!(
        check_permission(&permissions, &Permission::ShellExec("git status".to_string())).is_ok()
    );
    assert!(
        check_permission(&permissions, &Permission::ShellExec("git commit".to_string())).is_ok()
    );
    assert!(check_permission(&permissions, &Permission::ShellExec("grep".to_string())).is_err());

    assert!(
        check_permission(
            &permissions,
            &Permission::HttpFetch("https://api.example.com".to_string())
        )
        .is_ok()
    );
    assert!(
        check_permission(
            &permissions,
            &Permission::HttpFetch("https://www.example.com".to_string())
        )
        .is_ok()
    );
    assert!(
        check_permission(&permissions, &Permission::HttpFetch("http://malicious.com".to_string()))
            .is_err()
    );
}

#[test]
fn test_workflow_globals_permission_integration() {
    let yaml = r#"
name: permission-workflow
description: "Workflow with permission constraints"
globals:
  tools: [file_read, file_write]
  max_tool_iterations: 3
  timeout_seconds: 120
steps:
  - id: init
    type: initialize
    config:
      goal: "Work within permission boundaries"
    transitions:
      - condition: on_complete
        next: shell_step
  - id: shell_step
    type: shell_command
    config:
      command: echo
      args: ["test"]
    transitions:
      - condition: on_complete
        next: end
"#;

    let workflow: WorkflowDefinition =
        serde_yaml::from_str(yaml).expect("Failed to parse workflow");
    assert_eq!(workflow.name, "permission-workflow");
    assert_eq!(
        workflow.globals.tools,
        Some(vec!["file_read".to_string(), "file_write".to_string()])
    );

    let allowed_tools = workflow.globals.tools.unwrap();
    assert!(allowed_tools.contains(&"file_read".to_string()));
    assert!(allowed_tools.contains(&"file_write".to_string()));
    assert!(!allowed_tools.contains(&"shell_exec".to_string()));
}

#[test]
fn test_permission_set_from_allowed_patterns() {
    let permissions = PermissionSet::from_allowed_patterns(vec![
        "fs:read:/workspace/*",
        "shell:exec:echo",
        "shell:exec:cat",
        "llm:chat",
    ]);

    assert!(
        check_permission(&permissions, &Permission::FsRead("/workspace/src/main.rs".to_string()))
            .is_ok()
    );
    assert!(check_permission(&permissions, &Permission::ShellExec("echo".to_string())).is_ok());
    assert!(check_permission(&permissions, &Permission::ShellExec("cat".to_string())).is_ok());
    assert!(check_permission(&permissions, &Permission::LlmChat).is_ok());

    assert!(check_permission(&permissions, &Permission::FsRead("/etc/hosts".to_string())).is_err());
    assert!(check_permission(&permissions, &Permission::ShellExec("rm".to_string())).is_err());
}

#[test]
fn test_permission_set_parse_with_comments() {
    let input = r#"
# File system permissions
allow fs:read:/workspace/*
deny fs:read:/workspace/secret/*

# Shell permissions
allow shell:exec:git*
allow shell:exec:echo
allow shell:exec:ls

# AI permissions
allow llm:chat
"#;

    let permissions = PermissionSet::parse(input).expect("Failed to parse permission set");

    assert!(
        check_permission(&permissions, &Permission::FsRead("/workspace/src/lib.rs".to_string()))
            .is_ok()
    );
    assert!(
        check_permission(&permissions, &Permission::FsRead("/workspace/secret/key".to_string()))
            .is_err()
    );
    assert!(
        check_permission(&permissions, &Permission::ShellExec("git status".to_string())).is_ok()
    );
    assert!(check_permission(&permissions, &Permission::ShellExec("echo".to_string())).is_ok());
    assert!(check_permission(&permissions, &Permission::ShellExec("ls".to_string())).is_ok());
    assert!(check_permission(&permissions, &Permission::LlmChat).is_ok());
    assert!(
        check_permission(&permissions, &Permission::ShellExec("rm -rf /".to_string())).is_err()
    );
}

// ============================================================================
// Integration Tests: Workflow Engine + Session Manager
// ============================================================================

#[tokio::test]
async fn test_workflow_engine_with_session_manager() {
    let session_manager = SessionManager::new();

    let session = session_manager
        .create_session_with_id("workflow-session", "Workflow Test Session".to_string())
        .await;

    let workflow = WorkflowDefinition {
        name: "session-workflow".to_string(),
        description: Some("Workflow tied to a session".to_string()),
        globals: WorkflowGlobals::default(),
        steps: vec![Step {
            id: "init".to_string(),
            step_type: StepType::Initialize,
            config: json!({"goal": "Session integration test"}),
            transitions: vec![],
        }],
    };

    let mut engine = WorkflowEngine::new();
    engine
        .start_workflow(session.id.clone(), workflow.clone())
        .expect("Failed to start workflow for session");

    let active_workflow =
        engine.get_workflow(&session.id).expect("Workflow should be active for session");
    assert_eq!(active_workflow.definition.name, "session-workflow");
    assert_eq!(active_workflow.session_id, session.id);
}

#[tokio::test]
async fn test_multiple_sessions_with_workflows() {
    let session_manager = SessionManager::new();
    let mut engine = WorkflowEngine::new();

    let session1 =
        session_manager.create_session_with_id("session-1", "First Session".to_string()).await;
    let session2 =
        session_manager.create_session_with_id("session-2", "Second Session".to_string()).await;

    let workflow1 = WorkflowDefinition {
        name: "workflow-a".to_string(),
        description: None,
        globals: WorkflowGlobals::default(),
        steps: vec![make_test_step("step_a", StepType::Initialize)],
    };

    let workflow2 = WorkflowDefinition {
        name: "workflow-b".to_string(),
        description: None,
        globals: WorkflowGlobals::default(),
        steps: vec![make_test_step("step_b", StepType::AgentTurn)],
    };

    engine.start_workflow(session1.id.clone(), workflow1).unwrap();
    engine.start_workflow(session2.id.clone(), workflow2).unwrap();

    let wf1 = engine.get_workflow(&session1.id).unwrap();
    let wf2 = engine.get_workflow(&session2.id).unwrap();

    assert_eq!(wf1.definition.name, "workflow-a");
    assert_eq!(wf2.definition.name, "workflow-b");
    assert_ne!(wf1.session_id, wf2.session_id);
}
