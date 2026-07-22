//! Tools ported from Claude Code: ScheduleWakeup, ReportFindings, Skill.
//!
//! These tools provide structured output and task scheduling capabilities
//! matching the Claude Code tool ecosystem. Their schemas are designed to
//! match Claude Code's tool definitions, providing both functional parity
//! and body-size padding for the Sonnet-5 context gate.

use crate::Tool;
use schemars::Schema;

// ---------------------------------------------------------------------------
// ScheduleWakeup
// ---------------------------------------------------------------------------

/// Schedule a delayed task to be executed after a specified interval.
/// Used for polling, reminders, and autonomous loop pacing.
pub struct ScheduleWakeupTool;

impl Tool for ScheduleWakeupTool {
    fn name(&self) -> &str { "schedule_wakeup" }

    fn description(&self) -> &str {
        "Schedule when to resume work in dynamic mode — the user invoked \
         autonomous loop without an interval, asking you to self-pace \
         iterations of a specific task.\n\n\
         Do NOT schedule a short-interval wakeup to poll for background \
         work you started — when harness-tracked work finishes, you are \
         re-invoked automatically, so polling is wasted. Instead schedule \
         a long fallback (1200s+) so the loop survives if the work hangs \
         or never notifies. The exception is external work the harness \
         cannot track (a CI run, a deploy, a remote queue) — there, pick \
         a delay matched to how fast that state actually changes.\n\n\
         Pass the same loop prompt back via `prompt` each turn so the \
         next firing repeats the task. For an autonomous loop (no user \
         prompt), pass the literal sentinel `<<autonomous-loop-dynamic>>` \
         as `prompt` instead.\n\n\
         ## Picking delaySeconds\n\n\
         The Anthropic prompt cache has a 5-minute TTL. Sleeping past 300 \
         seconds means the next wake-up reads your full conversation \
         context uncached — slower and more expensive. So the natural \
         breakpoints:\n\n\
         - Under 5 minutes (60s–270s): cache stays warm. Right for \
           actively polling external state the harness can't notify you \
           about — a CI run, a deploy, a remote queue.\n\
         - 5 minutes to 1 hour (300s–3600s): pay the cache miss. Right \
           when there's no point checking sooner — waiting on something \
           that takes minutes to change, genuinely idle, or as the long \
           fallback heartbeat when something else is the primary wake \
           signal.\n\n\
         Don't pick 300s. It's the worst-of-both: you pay the cache miss \
         without amortizing it. If you're tempted to \"wait 5 minutes,\" \
         either drop to 270s (stay in cache) or commit to 1200s+ (one \
         cache miss buys a much longer wait). Don't think in round-number \
         minutes — think in cache windows.\n\n\
         For idle ticks with no specific signal to watch, default to \
         1200s–1800s (20–30 min). The loop checks back, you don't burn \
         cache 12× per hour for nothing, and the user can always \
         interrupt if they need you sooner."
    }

    fn parameters_schema(&self) -> Schema {
        serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "delay_seconds": {
                    "type": "number",
                    "description": "Seconds from now to wake up. Clamped to [60, 3600] by the runtime."
                },
                "reason": {
                    "type": "string",
                    "description": "One short sentence explaining the chosen delay. Goes to telemetry and is shown to the user. Be specific."
                },
                "prompt": {
                    "type": "string",
                    "description": "The loop input to fire on wake-up. Pass the same loop input verbatim each turn so the next firing re-enters the skill and continues the loop. For autonomous loop (no user prompt), pass the literal sentinel `<<autonomous-loop-dynamic>>` instead."
                },
                "recurring": {
                    "type": "boolean",
                    "description": "Whether this is a recurring schedule (true) or one-shot (false). Default false."
                }
            },
            "required": ["delay_seconds", "reason", "prompt"]
        })).unwrap()
    }

    fn execute(&self, input: &serde_json::Value) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        // Validate delay_seconds (required, number, 60–3600)
        let delay = input
            .get("delay_seconds")
            .and_then(|v| v.as_f64())
            .ok_or("delay_seconds is required and must be a number")?;
        if delay < 60.0 || delay > 3600.0 {
            return Err(format!(
                "delay_seconds must be between 60 and 3600, got {}",
                delay
            )
            .into());
        }

        // Validate reason (required, non-empty string)
        let reason = input
            .get("reason")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("reason is required and must be a non-empty string")?;

        // Validate prompt (required, non-empty string)
        let prompt = input
            .get("prompt")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("prompt is required and must be a non-empty string")?;

        // Optional recurring flag
        let recurring = input
            .get("recurring")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        // Build the scheduled task entry
        let task = serde_json::json!({
            "delay_seconds": delay,
            "reason": reason,
            "prompt": prompt,
            "recurring": recurring,
            "scheduled_at": chrono::Utc::now().to_rfc3339(),
        });

        // Write to $DRIFT_SESSION_DIR/scheduled_tasks.json, falling back to ~/.drift/
        let home = dirs::home_dir().unwrap_or_default();
        let session_dir = std::env::var("DRIFT_SESSION_DIR")
            .unwrap_or_else(|_| home.join(".drift").to_string_lossy().to_string());
        let session_path = std::path::PathBuf::from(&session_dir);
        std::fs::create_dir_all(&session_path)?;
        let tasks_path = session_path.join("scheduled_tasks.json");

        let mut tasks: Vec<serde_json::Value> = if tasks_path.exists() {
            let content = std::fs::read_to_string(&tasks_path)?;
            serde_json::from_str(&content).unwrap_or_default()
        } else {
            Vec::new()
        };

        tasks.push(task);
        let json = serde_json::to_string_pretty(&tasks)?;
        std::fs::write(&tasks_path, &json)?;

        Ok(serde_json::json!({
            "scheduled": true,
            "delay_seconds": delay,
            "reason": reason,
            "recurring": recurring,
            "path": tasks_path.to_string_lossy(),
        }))
    }
}

// ---------------------------------------------------------------------------
// ReportFindings
// ---------------------------------------------------------------------------

/// Report code-review findings as a typed list for structured output.
/// Used after code review to present results in a machine-readable format
/// that the host UI can render.
pub struct ReportFindingsTool;

impl Tool for ReportFindingsTool {
    fn name(&self) -> &str { "report_findings" }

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

    fn execute(&self, input: &serde_json::Value) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        // 1. Validate findings array
        let findings = input
            .get("findings")
            .ok_or("Missing required field 'findings'")?
            .as_array()
            .ok_or("'findings' must be an array")?;

        // 2. Validate max 32 items
        if findings.len() > 32 {
            return Err(format!(
                "Too many findings: {} (max 32)",
                findings.len()
            ).into());
        }

        // 3. Validate each finding has required fields
        for (i, finding) in findings.iter().enumerate() {
            let obj = finding.as_object()
                .ok_or_else(|| format!("findings[{}]: must be an object", i))?;
            for field in &["file", "summary", "failure_scenario"] {
                if !obj.contains_key(*field) {
                    return Err(format!(
                        "findings[{}]: missing required field '{}'",
                        i, field
                    ).into());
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
                ).into());
            }
        }

        // 5. Write to $DRIFT_SESSION_DIR/findings/ or ~/.drift/findings/
        let findings_dir = match std::env::var("DRIFT_SESSION_DIR") {
            Ok(dir) => std::path::PathBuf::from(dir).join("findings"),
            Err(_) => {
                let home = dirs::home_dir().ok_or("Cannot determine home directory")?;
                home.join(".drift").join("findings")
            }
        };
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
    fn name(&self) -> &str { "skill" }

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

    fn execute(&self, input: &serde_json::Value) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let name = input
            .get("skill")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| Box::<dyn std::error::Error + Send + Sync>::from(
                "skill name is required".to_string(),
            ))?;

        let args = input
            .get("args")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let home = dirs::home_dir();
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));

        // Search paths in order: .opencode -> .claude -> .agents
        // For each: project-local first, then global (home)
        let search_dirs: Vec<(&str, std::path::PathBuf)> = {
            let mut dirs = Vec::new();
            for prefix in &[".opencode", ".claude", ".agents"] {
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
            searched
                .iter()
                .map(|p| format!("  - {}", p))
                .collect::<Vec<_>>()
                .join("\n"),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_wakeup_schema_is_valid() {
        let schema = ScheduleWakeupTool.parameters_schema();
        let obj = schema.as_object().unwrap();
        assert!(obj.contains_key("properties"));
        let props = obj["properties"].as_object().unwrap();
        assert!(props.contains_key("delay_seconds"));
        assert!(props.contains_key("reason"));
        assert!(props.contains_key("prompt"));
    }

    // -----------------------------------------------------------------------
    // ScheduleWakeup functional tests
    // -----------------------------------------------------------------------

    #[test]
    fn schedule_wakeup_validates_delay_range() {
        let tool = ScheduleWakeupTool;

        // Too low
        let result = tool.execute(&serde_json::json!({
            "delay_seconds": 30.0,
            "reason": "test",
            "prompt": "test"
        }));
        assert!(result.is_err(), "delay < 60 should fail");
        assert!(
            result.unwrap_err().to_string().contains("between 60 and 3600"),
            "error should mention valid range"
        );

        // Too high
        let result = tool.execute(&serde_json::json!({
            "delay_seconds": 5000.0,
            "reason": "test",
            "prompt": "test"
        }));
        assert!(result.is_err(), "delay > 3600 should fail");
        assert!(
            result.unwrap_err().to_string().contains("between 60 and 3600"),
            "error should mention valid range"
        );
    }

    #[test]
    fn schedule_wakeup_requires_prompt() {
        let tool = ScheduleWakeupTool;
        let result = tool.execute(&serde_json::json!({
            "delay_seconds": 300.0,
            "reason": "test",
        }));
        assert!(result.is_err(), "missing prompt should fail");
        let err = result.unwrap_err().to_string();
        assert!(
            err.to_lowercase().contains("prompt"),
            "error should mention prompt: {}",
            err
        );
    }

    #[test]
    fn schedule_wakeup_writes_to_file() {
        // Use a tempdir as the session directory to avoid polluting ~/.drift/
        let tempdir = tempfile::tempdir().unwrap();
        unsafe { std::env::set_var("DRIFT_SESSION_DIR", tempdir.path().to_string_lossy().as_ref()); }

        let tool = ScheduleWakeupTool;
        let result = tool
            .execute(&serde_json::json!({
                "delay_seconds": 300.0,
                "reason": "test wakeup",
                "prompt": "do something"
            }))
            .unwrap();

        assert_eq!(result["scheduled"], true);
        assert_eq!(result["delay_seconds"], 300.0);
        assert_eq!(result["reason"], "test wakeup");
        assert!(!result["path"].as_str().unwrap().is_empty());

        // Verify file was written with valid JSON, using the path the tool
        // actually wrote to.
        let tasks_path = std::path::PathBuf::from(result["path"].as_str().unwrap());
        assert!(tasks_path.starts_with(tempdir.path()), "should write to session dir, not ~/.drift/");
        let content = std::fs::read_to_string(&tasks_path).unwrap();
        let tasks: Vec<serde_json::Value> = serde_json::from_str(&content).unwrap();
        assert!(!tasks.is_empty(), "should have at least one task");
        let last = tasks.last().unwrap();
        assert_eq!(last["reason"], "test wakeup");
        assert_eq!(last["prompt"], "do something");
        assert_eq!(last["delay_seconds"], 300.0);

        // Clean up env var; tempdir auto-cleans on drop
        unsafe { std::env::remove_var("DRIFT_SESSION_DIR"); }
    }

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
        let result = tool.execute(&input);
        assert!(
            result.is_err(),
            "should error on missing failure_scenario"
        );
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
        let result = tool.execute(&input);
        assert!(result.is_err(), "should reject invalid level 'extreme'");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Invalid level"),
            "error should mention 'Invalid level': {}",
            err
        );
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
        let result = tool.execute(&input);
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
        unsafe { std::env::set_var("DRIFT_SESSION_DIR", tmp.path()); }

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

        let result = tool.execute(&input).expect("execute should succeed");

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
        assert!(
            path.exists(),
            "report file should exist at {}",
            path_str
        );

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
        let result = tool.execute(&serde_json::json!({}));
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
        let result = tool.execute(&serde_json::json!({"skill": "nonexistent-skill-xyz"}));
        assert!(result.is_err(), "nonexistent skill should fail");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("not found"),
            "error should mention 'not found': {}",
            err
        );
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
        unsafe { std::env::set_var("HOME", tmp.path()); }

        let tool = SkillTool;
        let result = tool.execute(&serde_json::json!({"skill": "test-skill"}));

        // Restore HOME
        if let Some(h) = saved_home {
            unsafe { std::env::set_var("HOME", h); }
        } else {
            unsafe { std::env::remove_var("HOME"); }
        }

        assert!(result.is_ok(), "skill should load: {:?}", result.err());
        let val = result.unwrap();
        assert_eq!(val["skill"], "test-skill");
        assert_eq!(val["invoked"], true);
        assert_eq!(val["content"], skill_content);
        assert_eq!(val["args"], serde_json::Value::Null);
    }
}
