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

    pub fn check_termination(&self) -> bool {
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
                TerminationConfig::GoalCheck { .. } => {}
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

    pub fn run_iteration(&mut self, session_id: &SessionId) -> Result<LoopState, CoreError> {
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

        if active_loop.check_termination() {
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

        assert!(!active.check_termination());
        active.increment_iteration();
        assert!(!active.check_termination());
        active.increment_iteration();
        assert!(!active.check_termination());
        active.increment_iteration();
        assert!(active.check_termination());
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
        assert!(active.check_termination());

        active.increment_tool_calls();
        active.increment_iteration();
        assert!(!active.check_termination());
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

        let state = engine.run_iteration(&session_id).unwrap();
        assert_eq!(state, LoopState::Running);

        let state = engine.run_iteration(&session_id).unwrap();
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

        let result = engine.run_iteration(&session_id);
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
}
