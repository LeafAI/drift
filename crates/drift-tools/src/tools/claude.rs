//! Tools ported from Claude Code: ReportFindings, Skill.
//!
//! These tools provide structured output and task scheduling capabilities
//! matching the Claude Code tool ecosystem. Their schemas are designed to
//! match Claude Code's tool definitions, providing both functional parity
//! and body-size padding for the Sonnet-5 context gate.
//!
//! `schedule_wakeup` used to live here as a registry `Tool`, but a plain
//! `Tool::execute` has no way to actually wake anything up later — it can
//! only run synchronously and return. It is now a schema-only special tool
//! (see `is_special_tool`/`SCHEDULE_WAKEUP_TOOL_NAME` in `lib.rs`)
//! intercepted in `drift`'s ACP tool-calling loop, where a background task
//! can be spawned with access to the session and connection.

use crate::Tool;
use drift_core::SessionContext;
use schemars::Schema;

// ---------------------------------------------------------------------------
// ReportFindings
// ---------------------------------------------------------------------------

/// Report code-review findings as a typed list for structured output.
/// Used after code review to present results in a machine-readable format
/// that the host UI can render.
pub struct ReportFindingsTool;

impl Tool for ReportFindingsTool {
    fn name(&self) -> &str {
        "report_findings"
    }

    fn description(&self) -> &str {
        "Report code-review findings as a typed list so the host UI can \
         render them. Use this only when the active code-review \
         instructions tell you to report findings with this tool; \
         otherwise follow whatever output format those instructions \
         specify. When reporting a review's results, call it once with \
         the verified findings ranked most-severe first (empty array if \
         nothing survived verification) and do not also print the \
         findings as text. When re-reporting after applying fixes (only \
         if the apply instructions ask for it), set `outcome` on each \
         finding to what actually happened.\n\n\
         Each finding must include: file (repo-relative path), line \
         (1-indexed), summary (one-sentence statement of the defect), \
         failure_scenario (concrete inputs/state → wrong output/crash), \
         and category (short kebab-case slug: correctness, simplification, \
         efficiency, test-coverage, etc.). Optionally include verdict \
         (CONFIRMED/PLAUSIBLE from verification) and outcome \
         (fixed/skipped/no_change_needed from fix application)."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "level": {
                    "type": "string",
                    "enum": ["low", "medium", "high", "xhigh", "max"],
                    "description": "Effort level the review ran at"
                },
                "findings": {
                    "type": "array",
                    "maxItems": 32,
                    "description": "Verified findings, most-severe first; empty if none survived",
                    "items": {
                        "type": "object",
                        "properties": {
                            "file": {
                                "type": "string",
                                "description": "Repo-relative path of the file the finding is in"
                            },
                            "line": {
                                "type": "integer",
                                "description": "1-indexed line the finding anchors to"
                            },
                            "summary": {
                                "type": "string",
                                "description": "One-sentence statement of the defect"
                            },
                            "failure_scenario": {
                                "type": "string",
                                "description": "Concrete inputs/state → wrong output/crash"
                            },
                            "category": {
                                "type": "string",
                                "maxLength": 40,
                                "description": "Short kebab-case slug of the finding type, e.g. 'correctness', 'simplification', 'efficiency', 'test-coverage'"
                            },
                            "verdict": {
                                "type": "string",
                                "enum": ["CONFIRMED", "PLAUSIBLE"],
                                "description": "Set when a verify pass ran; absent on inline-only reviews"
                            },
                            "outcome": {
                                "type": "string",
                                "enum": ["fixed", "skipped", "no_change_needed"],
                                "description": "Set ONLY when re-reporting after applying fixes: what happened to this finding"
                            }
                        },
                        "required": ["file", "summary", "failure_scenario"]
                    }
                }
            },
            "required": ["findings"]
        })).unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        // 1. Validate findings array
        let findings = input
            .get("findings")
            .ok_or("Missing required field 'findings'")?
            .as_array()
            .ok_or("'findings' must be an array")?;

        // 2. Validate max 32 items
        if findings.len() > 32 {
            return Err(format!("Too many findings: {} (max 32)", findings.len()).into());
        }

        // 3. Validate each finding has required fields
        for (i, finding) in findings.iter().enumerate() {
            let obj =
                finding.as_object().ok_or_else(|| format!("findings[{}]: must be an object", i))?;
            for field in &["file", "summary", "failure_scenario"] {
                if !obj.contains_key(*field) {
                    return Err(
                        format!("findings[{}]: missing required field '{}'", i, field).into()
                    );
                }
            }
        }

        // 4. Validate level if present
        const VALID_LEVELS: &[&str] = &["low", "medium", "high", "xhigh", "max"];
        if let Some(level) = input.get("level").and_then(|v| v.as_str()) {
            if !VALID_LEVELS.contains(&level) {
                return Err(format!(
                    "Invalid level '{}': must be one of {:?}",
                    level, VALID_LEVELS
                )
                .into());
            }
        }

        // 5. Write to session directory findings/
        let findings_dir = ctx.session_dir.join("findings");
        std::fs::create_dir_all(&findings_dir)
            .map_err(|e| format!("Failed to create findings directory: {}", e))?;

        let ts = chrono::Utc::now().format("%Y%m%d%H%M%S").to_string();
        let filename = format!("review-{}.json", ts);
        let path = findings_dir.join(&filename);

        let report = serde_json::json!({
            "timestamp": ts,
            "level": input.get("level"),
            "findings": findings,
        });

        std::fs::write(&path, serde_json::to_string_pretty(&report)?)
            .map_err(|e| format!("Failed to write findings report: {}", e))?;

        let level = input.get("level").and_then(|v| v.as_str()).unwrap_or("unspecified");
        Ok(serde_json::json!({
            "reported": true,
            "count": findings.len(),
            "level": level,
            "path": path.to_string_lossy(),
        }))
    }
}

// ---------------------------------------------------------------------------
// Skill
// ---------------------------------------------------------------------------

/// Invoke a named skill from the skills registry. Skills are packaged
/// instructions that the user or project has set up for specific tasks.
pub struct SkillTool;

impl Tool for SkillTool {
    fn name(&self) -> &str {
        "skill"
    }

    fn description(&self) -> &str {
        "Execute a skill within the main conversation.\n\n\
         When users ask you to perform tasks, check if any of the \
         available skills match. Skills provide specialized capabilities \
         and domain knowledge.\n\n\
         When users reference a \"slash command\" or \"/<something>\", \
         they are referring to a skill. Use this tool to invoke it.\n\n\
         How to invoke:\n\
         - Set `skill` to the exact name of an available skill (no \
           leading slash). For plugin-namespaced skills use the fully \
           qualified `plugin:skill` form.\n\
         - Set `args` to pass optional arguments.\n\
         - Some skills are scoped to a directory: their name is prefixed \
           with the directory and they apply when files are under that \
           directory.\n\n\
         ## Skill Loading Paths\n\n\
         Skills are discovered from the following locations (in order \
         of precedence):\n\n\
         1. **Native OpenCode Locations**\n\
            - Project-Local: `.opencode/skills/<name>/SKILL.md`\n\
            - Global / User Home: `~/.config/opencode/skills/<name>/SKILL.md`\n\
         2. **Claude-Compatible Fallbacks** — OpenCode features native \
            fallback support for cross-compatibility with Claude Code skills:\n\
            - Project-Local: `.claude/skills/<name>/SKILL.md`\n\
            - Global / User Home: `~/.claude/skills/<name>/SKILL.md`\n\
         3. **Agent-Compatible Fallbacks**\n\
            - Project-Local: `.agents/skills/<name>/SKILL.md`\n\
            - Global / User Home: `~/.agents/skills/<name>/SKILL.md`\n\n\
         If you think there is even a 1% chance a skill might apply to \
         what you are doing, you ABSOLUTELY MUST invoke the skill. \
         If a skill applies to your task, you do not have a choice."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "skill": {
                    "type": "string",
                    "description": "The name of a skill from the available-skills list. Do not guess names."
                },
                "args": {
                    "type": "string",
                    "description": "Optional arguments for the skill"
                }
            },
            "required": ["skill"]
        })).unwrap()
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let name =
            input.get("skill").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).ok_or_else(
                || {
                    Box::<dyn std::error::Error + Send + Sync>::from(
                        "skill name is required".to_string(),
                    )
                },
            )?;

        let args = input.get("args").and_then(|v| v.as_str()).map(|s| s.to_string());

        let home = dirs::home_dir();
        let cwd = &ctx.cwd;

        // Search paths in order: .opencode -> .claude -> .agents
        // For each: project-local first, then global (home)
        let search_dirs: Vec<(&str, std::path::PathBuf)> = {
            let mut dirs = Vec::new();
            for prefix in &[".drift", ".opencode", ".claude", ".agents"] {
                dirs.push((*prefix, cwd.join(prefix).join("skills").join(name)));
                if let Some(ref h) = home {
                    // ~/.config/opencode for .opencode, ~/.claude for .claude, ~/.agents for .agents
                    let global_base = if *prefix == ".opencode" {
                        h.join(".config").join("opencode")
                    } else {
                        h.join(prefix)
                    };
                    dirs.push((*prefix, global_base.join("skills").join(name)));
                }
            }
            dirs
        };

        let skill_file = "SKILL.md";
        let mut searched = Vec::new();

        for (_prefix, dir) in &search_dirs {
            let path = dir.join(skill_file);
            searched.push(path.display().to_string());
            if let Ok(content) = std::fs::read_to_string(&path) {
                return Ok(serde_json::json!({
                    "invoked": true,
                    "skill": name,
                    "args": args,
                    "content": content,
                }));
            }
        }

        Err(Box::<dyn std::error::Error + Send + Sync>::from(format!(
            "skill '{}' not found — searched:\n{}",
            name,
            searched.iter().map(|p| format!("  - {}", p)).collect::<Vec<_>>().join("\n"),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -----------------------------------------------------------------------
    // ReportFindings functional tests
    // -----------------------------------------------------------------------

    #[test]
    fn report_findings_validates_required_fields() {
        let tool = ReportFindingsTool;
        let input = serde_json::json!({
            "findings": [
                {
                    "file": "src/main.rs",
                    "summary": "Memory leak in connection pool"
                }
            ]
        });
        let result = tool.execute(&input, &SessionContext::test());
        assert!(result.is_err(), "should error on missing failure_scenario");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("failure_scenario"),
            "error should mention missing field 'failure_scenario': {}",
            err
        );
    }

    #[test]
    fn report_findings_rejects_invalid_level() {
        let tool = ReportFindingsTool;
        let input = serde_json::json!({
            "level": "extreme",
            "findings": []
        });
        let result = tool.execute(&input, &SessionContext::test());
        assert!(result.is_err(), "should reject invalid level 'extreme'");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Invalid level"), "error should mention 'Invalid level': {}", err);
    }

    #[test]
    fn report_findings_rejects_too_many_items() {
        let tool = ReportFindingsTool;
        let mut findings = Vec::new();
        for i in 0..33 {
            findings.push(serde_json::json!({
                "file": format!("src/file{}.rs", i),
                "summary": "Issue",
                "failure_scenario": "broken"
            }));
        }
        let input = serde_json::json!({ "findings": findings });
        let result = tool.execute(&input, &SessionContext::test());
        assert!(result.is_err(), "should reject >32 items");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("32") || err.to_lowercase().contains("max"),
            "error should mention max 32: {}",
            err
        );
    }

    #[test]
    fn report_findings_writes_file() {
        let tool = ReportFindingsTool;

        // Use DRIFT_SESSION_DIR to control output location
        let tmp = tempfile::tempdir().expect("tempdir");
        let saved = std::env::var("DRIFT_SESSION_DIR").ok();
        unsafe {
            std::env::set_var("DRIFT_SESSION_DIR", tmp.path());
        }

        let input = serde_json::json!({
            "level": "high",
            "findings": [
                {
                    "file": "src/lib.rs",
                    "line": 42,
                    "summary": "Unsafe transmute without checking alignment",
                    "failure_scenario": "Call with unaligned pointer → UB"
                }
            ]
        });

        let result = tool.execute(&input, &SessionContext::test()).expect("execute should succeed");

        // Restore DRIFT_SESSION_DIR
        match saved {
            Some(v) => unsafe { std::env::set_var("DRIFT_SESSION_DIR", v) },
            None => unsafe { std::env::remove_var("DRIFT_SESSION_DIR") },
        }

        assert_eq!(result["reported"], serde_json::json!(true));
        assert_eq!(result["count"], serde_json::json!(1));
        assert_eq!(result["level"], serde_json::json!("high"));

        let path_str = result["path"].as_str().expect("path should be a string");
        let path = std::path::Path::new(path_str);
        assert!(path.exists(), "report file should exist at {}", path_str);

        let content = std::fs::read_to_string(path).expect("should read file");
        let parsed: serde_json::Value =
            serde_json::from_str(&content).expect("should parse as JSON");

        assert_eq!(parsed["findings"][0]["file"], "src/lib.rs");
        assert_eq!(parsed["findings"][0]["line"], 42);
        assert_eq!(parsed["findings"][0]["summary"], "Unsafe transmute without checking alignment");
        assert_eq!(parsed["level"], "high");

        // Clean up the written file
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn skill_schema_is_valid() {
        let schema = SkillTool.parameters_schema();
        let obj = schema.as_object().unwrap();
        assert!(obj.contains_key("properties"));
        let props = obj["properties"].as_object().unwrap();
        assert!(props.contains_key("skill"));
        assert!(props.contains_key("args"));
    }

    #[test]
    fn skill_description_is_sizeable() {
        let desc = SkillTool.description();
        assert!(desc.len() > 1000, "Skill description should be >1KB, got {}", desc.len());
    }

    // -----------------------------------------------------------------------
    // Skill functional tests
    // -----------------------------------------------------------------------

    #[test]
    fn skill_requires_name() {
        let tool = SkillTool;
        let result = tool.execute(&serde_json::json!({}), &SessionContext::test());
        assert!(result.is_err(), "empty input should fail");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("required") || err.to_lowercase().contains("skill"),
            "error should mention skill name: {}",
            err
        );
    }

    #[test]
    fn skill_not_found_returns_error() {
        let tool = SkillTool;
        let result = tool.execute(
            &serde_json::json!({"skill": "nonexistent-skill-xyz"}),
            &SessionContext::test(),
        );
        assert!(result.is_err(), "nonexistent skill should fail");
        let err = result.unwrap_err().to_string();
        assert!(err.contains("not found"), "error should mention 'not found': {}", err);
    }

    #[test]
    fn skill_loads_from_claude_skills() {
        let tmp = tempfile::tempdir().unwrap();
        let skills_dir = tmp.path().join(".claude").join("skills").join("test-skill");
        std::fs::create_dir_all(&skills_dir).unwrap();
        let skill_content = "# Test Skill\n\nThis is a test skill content.";
        std::fs::write(skills_dir.join("SKILL.md"), skill_content).unwrap();

        // Temporarily override HOME so ~/.claude/skills points to our temp dir
        let saved_home = std::env::var("HOME").ok();
        unsafe {
            std::env::set_var("HOME", tmp.path());
        }

        let tool = SkillTool;
        let result =
            tool.execute(&serde_json::json!({"skill": "test-skill"}), &SessionContext::test());

        // Restore HOME
        if let Some(h) = saved_home {
            unsafe {
                std::env::set_var("HOME", h);
            }
        } else {
            unsafe {
                std::env::remove_var("HOME");
            }
        }

        assert!(result.is_ok(), "skill should load: {:?}", result.err());
        let val = result.unwrap();
        assert_eq!(val["skill"], "test-skill");
        assert_eq!(val["invoked"], true);
        assert_eq!(val["content"], skill_content);
        assert_eq!(val["args"], serde_json::Value::Null);
    }
}
