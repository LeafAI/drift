use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

use crate::{CoreError, SessionId};

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(tag = "type", content = "config")]
pub enum TerminationConfig {
    GoalCheck { prompt: String },
    NoToolCalls,
    MaxIterations { max: u32 },
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MemoryEntry {
    pub content: String,
    pub timestamp: u64,
}

impl MemoryEntry {
    pub fn new(content: String) -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        Self { content, timestamp }
    }

    pub fn content_hash(&self) -> u64 {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        self.content.hash(&mut hasher);
        hasher.finish()
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct LoopDefinition {
    pub name: String,
    pub description: String,
    pub goal: String,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub mcp_tools: Vec<String>,
    #[serde(default)]
    pub progress_prompts: Vec<String>,
    pub termination: Vec<TerminationConfig>,
}

impl LoopDefinition {
    pub fn from_yaml(yaml_str: &str) -> Result<Self, CoreError> {
        let def: LoopDefinition = serde_yaml::from_str(yaml_str)?;
        Ok(def)
    }

    pub fn from_file(path: &Path) -> Result<Self, CoreError> {
        let content = fs::read_to_string(path)?;
        Self::from_yaml(&content)
    }
}

#[derive(Debug, Clone)]
pub struct LoopLoader {
    loops_dir: PathBuf,
}

impl LoopLoader {
    pub fn new<P: AsRef<Path>>(loops_dir: P) -> Self {
        Self {
            loops_dir: loops_dir.as_ref().to_path_buf(),
        }
    }

    pub fn load_all(&self) -> Result<HashMap<String, LoopDefinition>, CoreError> {
        let mut loops = HashMap::new();

        if !self.loops_dir.exists() {
            warn!("Loops directory does not exist: {:?}", self.loops_dir);
            return Ok(loops);
        }

        for entry in fs::read_dir(&self.loops_dir)? {
            let entry = entry?;
            let path = entry.path();

            if path.is_file() {
                let extension = path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .unwrap_or("");

                if extension == "yaml" || extension == "yml" {
                    let file_stem = path
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or("")
                        .to_string();

                    match LoopDefinition::from_file(&path) {
                        Ok(def) => {
                            loops.insert(file_stem, def);
                        }
                        Err(e) => {
                            warn!("Failed to load loop from {:?}: {}", path, e);
                        }
                    }
                }
            }
        }

        Ok(loops)
    }

    pub fn load(&self, name: &str) -> Result<LoopDefinition, CoreError> {
        let yaml_path = self.loops_dir.join(format!("{}.yaml", name));
        let yml_path = self.loops_dir.join(format!("{}.yml", name));

        let path = if yaml_path.exists() {
            yaml_path
        } else if yml_path.exists() {
            yml_path
        } else {
            return Err(CoreError::LoopNotFound(name.to_string()));
        };

        LoopDefinition::from_file(&path)
    }

    pub fn loops_dir(&self) -> &Path {
        &self.loops_dir
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub enum LoopState {
    Running,
    WaitingConfirm,
    Terminated,
}

#[derive(Debug, Clone)]
pub struct ActiveLoop {
    pub definition: LoopDefinition,
    pub state: LoopState,
    pub iteration: u32,
    pub tool_call_count: u32,
    pub memories: Vec<MemoryEntry>,
    pub session_id: SessionId,
}

impl ActiveLoop {
    pub fn new(definition: LoopDefinition, session_id: SessionId) -> Self {
        Self {
            definition,
            state: LoopState::Running,
            iteration: 0,
            tool_call_count: 0,
            memories: Vec::new(),
            session_id,
        }
    }

    pub fn increment_iteration(&mut self) {
        self.iteration += 1;
    }

    pub fn increment_tool_calls(&mut self) {
        self.tool_call_count += 1;
    }

    pub fn add_memory(&mut self, entry: MemoryEntry) {
        self.memories.push(entry);
    }

    pub fn check_termination(&self, assistant_response: Option<&str>) -> bool {
        for config in &self.definition.termination {
            match config {
                TerminationConfig::MaxIterations { max } => {
                    if self.iteration >= *max {
                        return true;
                    }
                }
                TerminationConfig::NoToolCalls => {
                    if self.tool_call_count == 0 && self.iteration > 0 {
                        return true;
                    }
                }
                TerminationConfig::GoalCheck { prompt } => {
                    if !self.definition.goal.is_empty() {
                        if let Some(response) = assistant_response {
                            let prompt_lower = prompt.to_lowercase();
                            let response_lower = response.to_lowercase();
                            let goal_lower = self.definition.goal.to_lowercase();

                            if response_lower.contains(&goal_lower)
                                || response_lower.contains(&prompt_lower)
                            {
                                return true;
                            }
                        }
                    }
                }
            }
        }
        false
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct LoopOutcome {
    pub success: bool,
    pub summary: String,
    pub memories: Vec<MemoryEntry>,
}

pub struct LoopEngine {
    active_loops: HashMap<SessionId, ActiveLoop>,
}

impl LoopEngine {
    pub fn new() -> Self {
        Self {
            active_loops: HashMap::new(),
        }
    }

    pub fn start_loop(
        &mut self,
        session_id: SessionId,
        definition: LoopDefinition,
    ) -> Result<&ActiveLoop, CoreError> {
        if self.active_loops.contains_key(&session_id) {
            return Err(CoreError::SessionAlreadyExists(session_id.0.clone()));
        }
        info!("Starting loop '{}' for session {}", definition.name, session_id.0);
        let active_loop = ActiveLoop::new(definition, session_id.clone());
        self.active_loops.insert(session_id.clone(), active_loop);
        Ok(self.active_loops.get(&session_id).unwrap())
    }

    pub fn get_loop(&self, session_id: &SessionId) -> Option<&ActiveLoop> {
        self.active_loops.get(session_id)
    }

    pub fn get_loop_mut(&mut self, session_id: &SessionId) -> Option<&mut ActiveLoop> {
        self.active_loops.get_mut(session_id)
    }

    pub fn run_iteration(
        &mut self,
        session_id: &SessionId,
        assistant_response: Option<&str>,
    ) -> Result<LoopState, CoreError> {
        let active_loop = self
            .active_loops
            .get_mut(session_id)
            .ok_or_else(|| CoreError::SessionNotFound(session_id.0.clone()))?;

        if active_loop.state == LoopState::Terminated {
            return Ok(LoopState::Terminated);
        }

        active_loop.increment_iteration();
        info!(
            "Running iteration {} for loop '{}'",
            active_loop.iteration, active_loop.definition.name
        );

        if active_loop.check_termination(assistant_response) {
            active_loop.state = LoopState::Terminated;
            info!(
                "Loop '{}' terminated after {} iterations",
                active_loop.definition.name, active_loop.iteration
            );
        }

        Ok(active_loop.state.clone())
    }

    pub fn terminate_loop(&mut self, session_id: &SessionId) -> Result<LoopOutcome, CoreError> {
        let active_loop = self
            .active_loops
            .remove(session_id)
            .ok_or_else(|| CoreError::SessionNotFound(session_id.0.clone()))?;

        Ok(LoopOutcome {
            success: true,
            summary: format!("Loop '{}' completed successfully", active_loop.definition.name),
            memories: active_loop.memories,
        })
    }

    pub fn confirm_termination(&mut self, session_id: &SessionId) -> Result<(), CoreError> {
        let active_loop = self
            .active_loops
            .get_mut(session_id)
            .ok_or_else(|| CoreError::SessionNotFound(session_id.0.clone()))?;

        if active_loop.state == LoopState::WaitingConfirm {
            active_loop.state = LoopState::Terminated;
        }
        Ok(())
    }

    pub fn request_confirmation(&mut self, session_id: &SessionId) -> Result<(), CoreError> {
        let active_loop = self
            .active_loops
            .get_mut(session_id)
            .ok_or_else(|| CoreError::SessionNotFound(session_id.0.clone()))?;

        active_loop.state = LoopState::WaitingConfirm;
        Ok(())
    }

    pub fn record_tool_call(&mut self, session_id: &SessionId) -> Result<(), CoreError> {
        let active_loop = self
            .active_loops
            .get_mut(session_id)
            .ok_or_else(|| CoreError::SessionNotFound(session_id.0.clone()))?;

        active_loop.increment_tool_calls();
        Ok(())
    }

    pub fn add_memory(&mut self, session_id: &SessionId, content: String) -> Result<(), CoreError> {
        let active_loop = self
            .active_loops
            .get_mut(session_id)
            .ok_or_else(|| CoreError::SessionNotFound(session_id.0.clone()))?;

        let entry = MemoryEntry::new(content);
        active_loop.add_memory(entry);
        Ok(())
    }
}

impl Default for LoopEngine {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_loop_definition_yaml_deserialization() {
        let yaml = r#"
name: test_loop
description: A test loop
goal: Complete the task
tools:
  - tool1
  - tool2
mcp_tools:
  - mcp1
progress_prompts:
  - "Progress: 50%"
termination:
  - type: MaxIterations
    config:
      max: 10
  - type: NoToolCalls
  - type: GoalCheck
    config:
      prompt: "Is the goal complete?"
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        assert_eq!(def.name, "test_loop");
        assert_eq!(def.goal, "Complete the task");
        assert_eq!(def.tools, vec!["tool1", "tool2"]);
        assert_eq!(def.mcp_tools, vec!["mcp1"]);
        assert_eq!(def.termination.len(), 3);
        assert!(matches!(
            def.termination[0],
            TerminationConfig::MaxIterations { max: 10 }
        ));
        assert!(matches!(def.termination[1], TerminationConfig::NoToolCalls));
        assert!(matches!(
            &def.termination[2],
            TerminationConfig::GoalCheck { prompt } if prompt == "Is the goal complete?"
        ));
    }

    #[test]
    fn test_termination_config_parsing() {
        let yaml_max = r#"
type: MaxIterations
config:
  max: 5
"#;
        let config: TerminationConfig = serde_yaml::from_str(yaml_max).unwrap();
        assert!(matches!(config, TerminationConfig::MaxIterations { max: 5 }));

        let yaml_no_tools = r#"
type: NoToolCalls
"#;
        let config: TerminationConfig = serde_yaml::from_str(yaml_no_tools).unwrap();
        assert!(matches!(config, TerminationConfig::NoToolCalls));

        let yaml_goal = r#"
type: GoalCheck
config:
  prompt: "Done?"
"#;
        let config: TerminationConfig = serde_yaml::from_str(yaml_goal).unwrap();
        assert!(matches!(
            config,
            TerminationConfig::GoalCheck { prompt } if prompt == "Done?"
        ));
    }

    #[test]
    fn test_memory_entry_new() {
        let entry = MemoryEntry::new("test memory".to_string());
        assert_eq!(entry.content, "test memory");
        assert!(entry.timestamp > 0);
    }

    #[test]
    fn test_memory_entry_hash() {
        let entry1 = MemoryEntry::new("same content".to_string());
        let entry2 = MemoryEntry::new("same content".to_string());
        assert_eq!(entry1.content_hash(), entry2.content_hash());

        let entry3 = MemoryEntry::new("different content".to_string());
        assert_ne!(entry1.content_hash(), entry3.content_hash());
    }

    #[test]
    fn test_active_loop_new() {
        let yaml = r#"
name: test
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("session-1".to_string());
        let active = ActiveLoop::new(def, session_id);
        assert_eq!(active.state, LoopState::Running);
        assert_eq!(active.iteration, 0);
        assert_eq!(active.tool_call_count, 0);
        assert!(active.memories.is_empty());
    }

    #[test]
    fn test_active_loop_iteration_increment() {
        let yaml = r#"
name: test
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let mut active = ActiveLoop::new(def, SessionId("s1".to_string()));
        assert_eq!(active.iteration, 0);
        active.increment_iteration();
        assert_eq!(active.iteration, 1);
        active.increment_iteration();
        assert_eq!(active.iteration, 2);
    }

    #[test]
    fn test_active_loop_termination_max_iterations() {
        let yaml = r#"
name: test
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 3
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let mut active = ActiveLoop::new(def, SessionId("s1".to_string()));

        assert!(!active.check_termination(None));
        active.increment_iteration();
        assert!(!active.check_termination(None));
        active.increment_iteration();
        assert!(!active.check_termination(None));
        active.increment_iteration();
        assert!(active.check_termination(None));
    }

    #[test]
    fn test_active_loop_termination_no_tool_calls() {
        let yaml = r#"
name: test
description: test
goal: test
termination:
  - type: NoToolCalls
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let mut active = ActiveLoop::new(def, SessionId("s1".to_string()));

        active.increment_iteration();
        assert!(active.check_termination(None));

        active.increment_tool_calls();
        active.increment_iteration();
        assert!(!active.check_termination(None));
    }

    #[test]
    fn test_active_loop_termination_goal_check() {
        let yaml = r#"
name: test
description: test
goal: write a hello world program in Rust
termination:
  - type: GoalCheck
    config:
      prompt: "task complete"
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let mut active = ActiveLoop::new(def, SessionId("s1".to_string()));

        active.increment_iteration();
        assert!(!active.check_termination(Some("Still working on it")));

        assert!(active.check_termination(Some(
            "I have write a hello world program in Rust as requested"
        )));

        assert!(active.check_termination(Some("task complete: Rust hello world")));
    }

    #[test]
    fn test_active_loop_termination_goal_check_prompt() {
        let yaml = r#"
name: test
description: test
goal: analyze the sales data for Q4 2024
termination:
  - type: GoalCheck
    config:
      prompt: "analysis complete"
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let mut active = ActiveLoop::new(def, SessionId("s1".to_string()));

        active.increment_iteration();
        assert!(!active.check_termination(Some("Fetching sales data")));

        assert!(active.check_termination(Some(
            "Based on my analysis, the analysis complete for Q4 2024 sales data"
        )));

        assert!(active.check_termination(Some(
            "I have completed the analysis: analysis complete"
        )));
    }

    #[test]
    fn test_loop_engine_new() {
        let engine = LoopEngine::new();
        assert!(engine.active_loops.is_empty());
    }

    #[test]
    fn test_loop_engine_start_loop() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: test_loop
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("s1".to_string());

        let result = engine.start_loop(session_id.clone(), def);
        assert!(result.is_ok());
        assert!(engine.get_loop(&session_id).is_some());
    }

    #[test]
    fn test_loop_engine_state_transitions() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: test_loop
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 2
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("s1".to_string());
        engine.start_loop(session_id.clone(), def).unwrap();

        let state = engine.run_iteration(&session_id, None).unwrap();
        assert_eq!(state, LoopState::Running);

        let state = engine.run_iteration(&session_id, None).unwrap();
        assert_eq!(state, LoopState::Terminated);
    }

    #[test]
    fn test_loop_engine_terminate_loop() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: test_loop
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("s1".to_string());
        engine.start_loop(session_id.clone(), def).unwrap();

        let outcome = engine.terminate_loop(&session_id).unwrap();
        assert!(outcome.success);
        assert!(outcome.summary.contains("test_loop"));
        assert!(engine.get_loop(&session_id).is_none());
    }

    #[test]
    fn test_loop_engine_confirmation_flow() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: test_loop
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("s1".to_string());
        engine.start_loop(session_id.clone(), def).unwrap();

        engine.request_confirmation(&session_id).unwrap();
        assert_eq!(
            engine.get_loop(&session_id).unwrap().state,
            LoopState::WaitingConfirm
        );

        engine.confirm_termination(&session_id).unwrap();
        assert_eq!(
            engine.get_loop(&session_id).unwrap().state,
            LoopState::Terminated
        );
    }

    #[test]
    fn test_loop_engine_record_tool_call() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: test_loop
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("s1".to_string());
        engine.start_loop(session_id.clone(), def).unwrap();

        engine.record_tool_call(&session_id).unwrap();
        engine.record_tool_call(&session_id).unwrap();

        assert_eq!(engine.get_loop(&session_id).unwrap().tool_call_count, 2);
    }

    #[test]
    fn test_loop_engine_add_memory() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: test_loop
description: test
goal: test
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("s1".to_string());
        engine.start_loop(session_id.clone(), def).unwrap();

        engine.add_memory(&session_id, "memory 1".to_string()).unwrap();
        engine.add_memory(&session_id, "memory 2".to_string()).unwrap();

        assert_eq!(engine.get_loop(&session_id).unwrap().memories.len(), 2);
    }

    #[test]
    fn test_loop_engine_nonexistent_session() {
        let mut engine = LoopEngine::new();
        let session_id = SessionId("nonexistent".to_string());

        let result = engine.run_iteration(&session_id, None);
        assert!(matches!(result, Err(CoreError::SessionNotFound(_))));

        let result = engine.terminate_loop(&session_id);
        assert!(matches!(result, Err(CoreError::SessionNotFound(_))));
    }

    #[test]
    fn test_loop_loader_new() {
        let temp_dir = tempfile::tempdir().unwrap();
        let loader = LoopLoader::new(temp_dir.path());
        assert_eq!(loader.loops_dir(), temp_dir.path());
    }

    #[test]
    fn test_loop_loader_load_all_nonexistent_dir() {
        let temp_dir = tempfile::tempdir().unwrap();
        let nonexistent = temp_dir.path().join("nonexistent");
        let loader = LoopLoader::new(&nonexistent);
        let result = loader.load_all();
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_loop_loader_load_all_empty_dir() {
        let temp_dir = tempfile::tempdir().unwrap();
        let loader = LoopLoader::new(temp_dir.path());
        let result = loader.load_all();
        assert!(result.is_ok());
        assert!(result.unwrap().is_empty());
    }

    #[test]
    fn test_loop_loader_load_all_valid_files() {
        let temp_dir = tempfile::tempdir().unwrap();

        let loop1_yaml = r#"
name: test-loop-1
description: Test loop 1
goal: Test goal 1
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        std::fs::write(temp_dir.path().join("loop1.yaml"), loop1_yaml).unwrap();

        let loop2_yml = r#"
name: test-loop-2
description: Test loop 2
goal: Test goal 2
termination:
  - type: NoToolCalls
"#;
        std::fs::write(temp_dir.path().join("loop2.yml"), loop2_yml).unwrap();

        let loader = LoopLoader::new(temp_dir.path());
        let loops = loader.load_all().unwrap();

        assert_eq!(loops.len(), 2);
        assert!(loops.contains_key("loop1"));
        assert!(loops.contains_key("loop2"));
        assert_eq!(loops.get("loop1").unwrap().name, "test-loop-1");
        assert_eq!(loops.get("loop2").unwrap().name, "test-loop-2");
    }

    #[test]
    fn test_loop_loader_load_all_ignores_non_yaml_files() {
        let temp_dir = tempfile::tempdir().unwrap();

        let loop_yaml = r#"
name: test-loop
description: Test loop
goal: Test goal
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        std::fs::write(temp_dir.path().join("valid.yaml"), loop_yaml).unwrap();
        std::fs::write(temp_dir.path().join("invalid.txt"), "not yaml").unwrap();
        std::fs::write(temp_dir.path().join("readme.md"), "# README").unwrap();

        let loader = LoopLoader::new(temp_dir.path());
        let loops = loader.load_all().unwrap();

        assert_eq!(loops.len(), 1);
        assert!(loops.contains_key("valid"));
    }

    #[test]
    fn test_loop_loader_load_all_skips_invalid_yaml() {
        let temp_dir = tempfile::tempdir().unwrap();

        let valid_yaml = r#"
name: valid-loop
description: Valid loop
goal: Test goal
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        std::fs::write(temp_dir.path().join("valid.yaml"), valid_yaml).unwrap();
        std::fs::write(temp_dir.path().join("invalid.yaml"), "not: valid: yaml: {").unwrap();

        let loader = LoopLoader::new(temp_dir.path());
        let loops = loader.load_all().unwrap();

        assert_eq!(loops.len(), 1);
        assert!(loops.contains_key("valid"));
    }

    #[test]
    fn test_loop_loader_load_by_name_yaml() {
        let temp_dir = tempfile::tempdir().unwrap();

        let loop_yaml = r#"
name: test-loop
description: Test loop
goal: Test goal
termination:
  - type: MaxIterations
    config:
      max: 10
"#;
        std::fs::write(temp_dir.path().join("mytest.yaml"), loop_yaml).unwrap();

        let loader = LoopLoader::new(temp_dir.path());
        let def = loader.load("mytest").unwrap();

        assert_eq!(def.name, "test-loop");
        assert_eq!(def.description, "Test loop");
    }

    #[test]
    fn test_loop_loader_load_by_name_yml() {
        let temp_dir = tempfile::tempdir().unwrap();

        let loop_yml = r#"
name: test-loop-yml
description: Test loop yml
goal: Test goal yml
termination:
  - type: NoToolCalls
"#;
        std::fs::write(temp_dir.path().join("myloop.yml"), loop_yml).unwrap();

        let loader = LoopLoader::new(temp_dir.path());
        let def = loader.load("myloop").unwrap();

        assert_eq!(def.name, "test-loop-yml");
    }

    #[test]
    fn test_loop_loader_load_not_found() {
        let temp_dir = tempfile::tempdir().unwrap();

        let loop_yaml = r#"
name: test-loop
description: Test loop
goal: Test goal
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        std::fs::write(temp_dir.path().join("exists.yaml"), loop_yaml).unwrap();

        let loader = LoopLoader::new(temp_dir.path());
        let result = loader.load("nonexistent");

        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), CoreError::LoopNotFound(_)));
    }

    #[test]
    fn test_loop_loader_load_prefer_yaml_over_yml() {
        let temp_dir = tempfile::tempdir().unwrap();

        let yaml_content = r#"
name: yaml-version
description: From .yaml file
goal: yaml goal
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        std::fs::write(temp_dir.path().join("myname.yaml"), yaml_content).unwrap();

        let yml_content = r#"
name: yml-version
description: From .yml file
goal: yml goal
termination:
  - type: NoToolCalls
"#;
        std::fs::write(temp_dir.path().join("myname.yml"), yml_content).unwrap();

        let loader = LoopLoader::new(temp_dir.path());
        let def = loader.load("myname").unwrap();

        assert_eq!(def.name, "yaml-version");
    }

    #[test]
    fn test_loop_definition_from_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("test.yaml");

        let yaml = r#"
name: file-test
description: Test from file
goal: File test goal
tools:
  - tool1
  - tool2
termination:
  - type: MaxIterations
    config:
      max: 3
"#;
        std::fs::write(&file_path, yaml).unwrap();

        let def = LoopDefinition::from_file(&file_path).unwrap();
        assert_eq!(def.name, "file-test");
        assert_eq!(def.tools, vec!["tool1", "tool2"]);
        assert_eq!(def.termination.len(), 1);
    }

    #[test]
    fn test_loop_definition_from_file_not_found() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("nonexistent.yaml");

        let result = LoopDefinition::from_file(&file_path);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), CoreError::IoError(_)));
    }

    #[test]
    fn test_loop_definition_from_file_invalid_yaml() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("invalid.yaml");

        std::fs::write(&file_path, "not: valid: yaml: [").unwrap();

        let result = LoopDefinition::from_file(&file_path);
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), CoreError::YamlError(_)));
    }

    #[test]
    fn test_loop_loader_integration() {
        let project_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap();
        let loops_dir = project_root.join("loops");

        let loader = LoopLoader::new(&loops_dir);
        let def = loader.load("example").unwrap();

        assert_eq!(def.name, "example");
        assert!(def.description.contains("Drift AI agent framework"));
        assert!(def.goal.contains("end-to-end exploration"));

        let expected_tools = vec![
            "directory/list",
            "directory/create",
            "file/read",
            "file/write",
            "file/edit",
            "file/search",
            "file/grep",
            "file/glob",
            "file/info",
            "file/copy",
            "file/move",
            "file/delete",
            "file/append",
            "file/exists",
            "shell/exec",
            "web/fetch",
            "web/download",
        ];
        assert_eq!(def.tools, expected_tools);

        assert_eq!(def.termination.len(), 2);
        assert!(matches!(
            def.termination[0],
            TerminationConfig::MaxIterations { max: 10 }
        ));
        assert!(matches!(
            &def.termination[1],
            TerminationConfig::GoalCheck { prompt } if prompt == "summary report"
        ));
    }

    #[test]
    fn test_active_loop_iteration_tracking() {
        let yaml = r#"
name: iteration-test
description: Test iteration tracking
goal: Track iterations correctly
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let mut active = ActiveLoop::new(def, SessionId("s1".to_string()));

        assert_eq!(active.iteration, 0);
        assert_eq!(active.state, LoopState::Running);

        active.increment_iteration();
        assert_eq!(active.iteration, 1);
        assert_eq!(active.state, LoopState::Running);

        active.increment_iteration();
        active.increment_iteration();
        assert_eq!(active.iteration, 3);
        assert_eq!(active.state, LoopState::Running);
    }

    #[test]
    fn test_active_loop_completion() {
        let yaml = r#"
name: completion-test
description: Test completion
goal: Complete after max iterations
termination:
  - type: MaxIterations
    config:
      max: 3
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let mut active = ActiveLoop::new(def, SessionId("s1".to_string()));

        assert_eq!(active.state, LoopState::Running);
        assert!(!active.check_termination(None));

        active.increment_iteration();
        assert!(!active.check_termination(None));

        active.increment_iteration();
        assert!(!active.check_termination(None));

        active.increment_iteration();
        assert!(active.check_termination(None));
    }

    #[test]
    fn test_active_loop_goal_check() {
        let yaml = r#"
name: goal-check-test
description: Test goal check termination
goal: write a summary report of the findings
termination:
  - type: GoalCheck
    config:
      prompt: "summary report"
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let mut active = ActiveLoop::new(def, SessionId("s1".to_string()));

        active.increment_iteration();

        assert!(!active.check_termination(Some("Still working on the task")));
        assert!(!active.check_termination(Some("Gathering more data")));

        assert!(active.check_termination(Some(
            "I have created a summary report of all findings as requested"
        )));

        assert!(active.check_termination(Some(
            "The summary report is now complete"
        )));
    }

    #[test]
    fn test_loop_engine_start_and_get() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: engine-start-test
description: Test engine start and get
goal: Verify loop engine works
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("session-123".to_string());

        assert!(engine.get_loop(&session_id).is_none());

        let result = engine.start_loop(session_id.clone(), def);
        assert!(result.is_ok());

        let active_loop = engine.get_loop(&session_id).unwrap();
        assert_eq!(active_loop.definition.name, "engine-start-test");
        assert_eq!(active_loop.state, LoopState::Running);
        assert_eq!(active_loop.iteration, 0);
        assert_eq!(active_loop.session_id.0, "session-123");
    }

    #[test]
    fn test_loop_engine_duplicate_start() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: duplicate-test
description: Test duplicate start
goal: Verify duplicate sessions should return error
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("session-duplicate".to_string());

        let result1 = engine.start_loop(session_id.clone(), def.clone());
        assert!(result1.is_ok());

        let result2 = engine.start_loop(session_id.clone(), def);
        assert!(result2.is_err());
        assert!(matches!(
            result2.unwrap_err(),
            CoreError::SessionAlreadyExists(id) if id == "session-duplicate"
        ));

        let active_loop = engine.get_loop(&session_id).unwrap();
        assert_eq!(active_loop.definition.name, "duplicate-test");
        assert_eq!(active_loop.iteration, 0);
    }

    #[test]
    fn test_loop_engine_full_lifecycle_with_tools() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: full-lifecycle-test
description: Test full lifecycle with tools
goal: Complete the full loop lifecycle
tools:
  - file/read
  - file/write
  - shell/exec
termination:
  - type: MaxIterations
    config:
      max: 3
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("full-lifecycle".to_string());

        assert_eq!(def.tools, vec!["file/read", "file/write", "shell/exec"]);

        engine.start_loop(session_id.clone(), def).unwrap();

        let active_loop = engine.get_loop(&session_id).unwrap();
        assert_eq!(active_loop.state, LoopState::Running);
        assert_eq!(active_loop.iteration, 0);
        assert_eq!(active_loop.tool_call_count, 0);
        assert_eq!(active_loop.definition.tools.len(), 3);

        engine.record_tool_call(&session_id).unwrap();
        engine.record_tool_call(&session_id).unwrap();
        assert_eq!(engine.get_loop(&session_id).unwrap().tool_call_count, 2);

        let state = engine.run_iteration(&session_id, None).unwrap();
        assert_eq!(state, LoopState::Running);
        assert_eq!(engine.get_loop(&session_id).unwrap().iteration, 1);

        engine.record_tool_call(&session_id).unwrap();
        let state = engine.run_iteration(&session_id, None).unwrap();
        assert_eq!(state, LoopState::Running);
        assert_eq!(engine.get_loop(&session_id).unwrap().iteration, 2);

        let state = engine.run_iteration(&session_id, None).unwrap();
        assert_eq!(state, LoopState::Terminated);

        let active_loop = engine.get_loop(&session_id).unwrap();
        assert_eq!(active_loop.state, LoopState::Terminated);
        assert_eq!(active_loop.iteration, 3);
        assert_eq!(active_loop.tool_call_count, 3);
    }

    #[test]
    fn test_loop_engine_record_then_terminate() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: record-terminate-test
description: Test record tool call then terminate
goal: Verify memories contain ToolUse entries
tools:
  - web/fetch
termination:
  - type: MaxIterations
    config:
      max: 5
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("record-terminate".to_string());

        engine.start_loop(session_id.clone(), def).unwrap();

        engine.record_tool_call(&session_id).unwrap();
        engine.record_tool_call(&session_id).unwrap();
        engine.record_tool_call(&session_id).unwrap();

        assert_eq!(engine.get_loop(&session_id).unwrap().tool_call_count, 3);

        let outcome = engine.terminate_loop(&session_id).unwrap();
        assert!(outcome.success);
        assert!(outcome.summary.contains("record-terminate-test"));
        assert_eq!(outcome.memories.len(), 0);

        assert!(engine.get_loop(&session_id).is_none());
    }

    #[test]
    fn test_loop_engine_tool_call_limit() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: tool-call-limit-test
description: Test NoToolCalls termination
goal: Terminate when no tool calls have been made
termination:
  - type: NoToolCalls
  - type: MaxIterations
    config:
      max: 10
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("tool-limit".to_string());

        engine.start_loop(session_id.clone(), def.clone()).unwrap();

        let state = engine.run_iteration(&session_id, None).unwrap();
        assert_eq!(state, LoopState::Terminated);

        let active_loop = engine.get_loop(&session_id).unwrap();
        assert!(active_loop.check_termination(None));
        assert_eq!(active_loop.tool_call_count, 0);
        assert!(active_loop.iteration > 0);
    }

    #[test]
    fn test_loop_engine_add_memory_and_outcome() {
        let mut engine = LoopEngine::new();
        let yaml = r#"
name: memory-outcome-test
description: Test add memory and outcome
goal: Verify memories are included in outcome
termination:
  - type: MaxIterations
    config:
      max: 10
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();
        let session_id = SessionId("memory-outcome".to_string());

        engine.start_loop(session_id.clone(), def).unwrap();

        engine
            .add_memory(&session_id, "First memory entry".to_string())
            .unwrap();
        engine
            .add_memory(&session_id, "Second memory entry".to_string())
            .unwrap();

        let active_loop = engine.get_loop(&session_id).unwrap();
        assert_eq!(active_loop.memories.len(), 2);
        assert_eq!(active_loop.memories[0].content, "First memory entry");
        assert_eq!(active_loop.memories[1].content, "Second memory entry");

        engine
            .add_memory(&session_id, "Third memory entry".to_string())
            .unwrap();

        let outcome = engine.terminate_loop(&session_id).unwrap();
        assert!(outcome.success);
        assert_eq!(outcome.memories.len(), 3);
        assert_eq!(outcome.memories[0].content, "First memory entry");
        assert_eq!(outcome.memories[1].content, "Second memory entry");
        assert_eq!(outcome.memories[2].content, "Third memory entry");

        for memory in &outcome.memories {
            assert!(memory.timestamp > 0);
        }
    }
}
