//! Hook execution engine: runs the command hooks configured for one
//! [`HookEvent`](crate::hooks_config::HookEvent) in parallel and reduces
//! their exit-code/JSON results into a single [`HookOutcome`] the caller
//! acts on.
//!
//! Mirrors Claude Code's contract exactly (see the design discussion): a
//! hook receives the event's JSON input on stdin; exit 0 means success and
//! any JSON on stdout is parsed for a decision; exit 2 means a blocking
//! error, with stderr as the human-readable reason; any other exit code is
//! a non-blocking error, logged but otherwise ignored.

use crate::hooks_config::{self, HookEvent, HooksConfig};
use serde::{Deserialize, Serialize};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Default per-hook timeout when a [`HookHandler`](crate::hooks_config::HookHandler)
/// doesn't set its own -- comfortably under drift's own outer per-tool-call
/// and per-turn timeout budgets (the same class of bug documented on
/// `WebFetchTool`'s `HEADLESS_TIMEOUT`: a hook that's allowed to run longer
/// than the caller's own patience just gets abandoned mid-flight instead of
/// cleanly reporting a timeout).
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(20);

/// A single blocking decision surfaced by exit code 2 or `decision: "block"`
/// JSON, or an allow/deny/ask verdict from `PreToolUse`-style
/// `permission_decision` JSON. Distinct from a hook that ran successfully
/// with no opinion (silence -- exit 0, no relevant JSON field -- always
/// means "no decision," never "deny").
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HookDecision {
    /// No hook expressed an opinion; the caller proceeds as if hooks were
    /// absent.
    #[default]
    None,
    /// A `PreToolUse`-style hook explicitly allowed the action (only
    /// meaningful for events with an allow/deny/ask contract).
    Allow { reason: Option<String> },
    /// A hook blocked the action. `reason` is shown to the model (matches
    /// Claude Code: the blocking reason is caller-facing, not just a log
    /// line) since the whole point of a blocking hook is to redirect the
    /// model's next action.
    Deny { reason: String },
    /// A hook wants the user asked interactively (only meaningful for
    /// `PreToolUse`; other events treat this the same as `None`).
    Ask { reason: Option<String> },
}

/// The reduced result of running every matching hook for one event.
#[derive(Debug, Clone, Default)]
pub struct HookOutcome {
    /// The strongest decision across all hooks that ran, using the
    /// precedence `Deny` > `Ask` > `Allow` > `None` (matches Claude Code's
    /// PreToolUse precedence, generalized to every event this engine
    /// supports).
    pub decision: HookDecision,
    /// `additional_context` strings collected from every hook that
    /// returned one, concatenated in hook-execution order. Fed back to the
    /// model as extra context, mirroring Claude Code's `additionalContext`.
    pub additional_context: Vec<String>,
    /// `updated_input`, if any hook returned one. Only meaningful for
    /// `PreToolUse`; the last hook to set it wins (hooks that need strict
    /// ordering guarantees should be the only handler in their matcher
    /// group -- this engine does not attempt to merge partial updates from
    /// multiple hooks).
    pub updated_input: Option<serde_json::Value>,
    /// Per-hook results, in execution order, for logging/debugging. Never
    /// used for control flow -- `decision` is already the reduced verdict.
    pub results: Vec<SingleHookResult>,
}

/// One hook handler's raw outcome, kept for diagnostics (`drift hooks debug`
/// equivalent, structured logging) even though only `decision`-shaped
/// fields feed back into [`HookOutcome`].
#[derive(Debug, Clone)]
pub struct SingleHookResult {
    pub command: String,
    pub outcome: RawHookOutcome,
}

#[derive(Debug, Clone)]
pub enum RawHookOutcome {
    /// Exit 0. `parsed` is `Some` when stdout was valid JSON matching
    /// [`HookJsonOutput`]; `None` when stdout was empty or not JSON (still
    /// success, just no structured decision).
    Success { parsed: Option<HookJsonOutput> },
    /// Exit 2: blocking error. `stderr` is the reason shown to the model.
    Blocked { stderr: String },
    /// Any other non-zero exit: non-blocking error, logged only.
    NonBlockingError { exit_code: Option<i32>, stderr: String },
    /// The hook didn't finish within its timeout and was killed.
    TimedOut,
    /// The hook process couldn't even be spawned (bad command, missing
    /// executable, permission denied, ...).
    SpawnFailed { error: String },
}

/// The JSON shape a hook may print to stdout on exit 0. Deliberately a
/// subset of Claude Code's schema -- see the design discussion for which
/// fields are in scope for v1 (`permission_decision`/`decision`/
/// `additional_context`/`updated_input`; no `continue`/`stopReason`/
/// `terminalSequence`/`systemMessage` yet).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct HookJsonOutput {
    /// `PreToolUse`-only: `"allow"`, `"deny"`, or `"ask"`.
    #[serde(default)]
    pub permission_decision: Option<String>,
    #[serde(default)]
    pub permission_decision_reason: Option<String>,
    /// Non-`PreToolUse` blocking field: `"block"` denies with `reason`.
    #[serde(default)]
    pub decision: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub additional_context: Option<String>,
    /// `PreToolUse`-only: replaces the tool's input before execution.
    #[serde(default)]
    pub updated_input: Option<serde_json::Value>,
}

/// Runs every hook matched for `event` against `input`, in parallel, and
/// reduces their outcomes into one [`HookOutcome`]. `matcher_value` is the
/// value matcher groups are evaluated against (a tool name for
/// `PreToolUse`/`PostToolUse`/`PostToolUseFailure`; `""` for events with no
/// matcher concept, which makes every group with no matcher or `"*"` fire
/// and every group with a specific matcher never fire).
///
/// `input` is serialized once and sent as-is to every hook's stdin; callers
/// build it from the event-specific fields documented per event (mirrors
/// Claude Code's common + per-event input fields).
pub async fn run_hooks(
    config: &HooksConfig,
    event: HookEvent,
    matcher_value: &str,
    input: &serde_json::Value,
) -> HookOutcome {
    run_hooks_with_path(config, event, matcher_value, input, None).await
}

/// Like [`run_hooks`], but applies an optional `PATH` override to each
/// spawned hook subprocess when provided.
pub async fn run_hooks_with_path(
    config: &HooksConfig,
    event: HookEvent,
    matcher_value: &str,
    input: &serde_json::Value,
    path_override: Option<&std::ffi::OsStr>,
) -> HookOutcome {
    run_hooks_in(config, event, matcher_value, input, path_override, Default::default()).await
}

/// [`run_hooks_with_path`] for a session, whose variables each hook gets too.
pub async fn run_hooks_in(
    config: &HooksConfig,
    event: HookEvent,
    matcher_value: &str,
    input: &serde_json::Value,
    path_override: Option<&std::ffi::OsStr>,
    env: drift_core::SessionEnv,
) -> HookOutcome {
    let groups = config.groups_for(event);
    if groups.is_empty() {
        return HookOutcome::default();
    }

    let input_bytes = match serde_json::to_vec(input) {
        Ok(bytes) => bytes,
        Err(_) => return HookOutcome::default(),
    };

    let mut handles = Vec::new();
    for group in groups {
        if !hooks_config::matches(group.matcher.as_deref(), matcher_value) {
            continue;
        }
        for handler in &group.hooks {
            let command = handler.command.clone();
            let timeout = handler.timeout.map(Duration::from_secs).unwrap_or(DEFAULT_HOOK_TIMEOUT);
            let input_bytes = input_bytes.clone();
            let path_override = path_override.map(std::ffi::OsStr::to_os_string);
            let env = env.clone();
            handles.push(tokio::spawn(async move {
                let outcome =
                    run_one_hook(&command, &input_bytes, timeout, path_override.as_deref(), &env)
                        .await;
                SingleHookResult { command, outcome }
            }));
        }
    }

    let mut results = Vec::with_capacity(handles.len());
    for handle in handles {
        match handle.await {
            Ok(result) => results.push(result),
            // A panic inside the spawned task (should not happen -- there is
            // no application logic in `run_one_hook` that can panic on
            // ordinary input) is treated the same as a non-blocking error
            // rather than propagated, since one hook misbehaving must never
            // take down the caller's tool-calling loop.
            Err(join_error) => results.push(SingleHookResult {
                command: "<unknown>".to_string(),
                outcome: RawHookOutcome::SpawnFailed { error: join_error.to_string() },
            }),
        }
    }

    reduce(results)
}

/// Spawns `command` in shell form (`sh -c`, matching Claude Code's default
/// shell-form command hooks -- see the design discussion for why exec-form
/// `args` support is deferred), writes `input` to its stdin, and classifies
/// the result per the exit-code/JSON contract documented on
/// [`RawHookOutcome`].
async fn run_one_hook(
    command: &str,
    input: &[u8],
    timeout: Duration,
    path_override: Option<&std::ffi::OsStr>,
    env: &[(String, String)],
) -> RawHookOutcome {
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(path) = path_override {
        cmd.env("PATH", path);
    }
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return RawHookOutcome::SpawnFailed { error: e.to_string() },
    };

    // Write stdin and drop the handle (closing it) before awaiting output,
    // so a hook that reads until EOF (the documented contract, matching
    // `cat` in every reference script) doesn't block forever waiting for
    // more input.
    if let Some(mut stdin) = child.stdin.take() {
        // A hook that doesn't read stdin at all (closes it immediately,
        // exits fast) can make this write fail with a broken pipe; that is
        // not itself an error condition for the hook -- only the exit code
        // and stdout/stderr, read below, matter.
        let _ = stdin.write_all(input).await;
        drop(stdin);
    }

    let wait_result = tokio::time::timeout(timeout, child.wait_with_output()).await;
    let output = match wait_result {
        Ok(Ok(output)) => output,
        Ok(Err(e)) => return RawHookOutcome::SpawnFailed { error: e.to_string() },
        Err(_elapsed) => return RawHookOutcome::TimedOut,
    };

    let exit_code = output.status.code();
    match exit_code {
        Some(0) => {
            let parsed = serde_json::from_slice::<HookJsonOutput>(&output.stdout).ok();
            RawHookOutcome::Success { parsed }
        }
        Some(2) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            RawHookOutcome::Blocked { stderr }
        }
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            RawHookOutcome::NonBlockingError { exit_code, stderr }
        }
    }
}

/// Reduces a batch of per-hook results into one [`HookOutcome`], applying
/// the `Deny` > `Ask` > `Allow` > `None` precedence documented on
/// [`HookDecision`].
fn reduce(results: Vec<SingleHookResult>) -> HookOutcome {
    let mut outcome = HookOutcome { results: results.clone(), ..Default::default() };

    for result in &results {
        match &result.outcome {
            RawHookOutcome::Blocked { stderr } => {
                escalate(
                    &mut outcome.decision,
                    HookDecision::Deny {
                        reason: if stderr.is_empty() {
                            format!("blocked by hook: {}", result.command)
                        } else {
                            stderr.clone()
                        },
                    },
                );
            }
            RawHookOutcome::Success { parsed: Some(json) } => {
                if let Some(ctx) = &json.additional_context {
                    outcome.additional_context.push(ctx.clone());
                }
                if let Some(input) = &json.updated_input {
                    outcome.updated_input = Some(input.clone());
                }
                match json.permission_decision.as_deref() {
                    Some("deny") => escalate(
                        &mut outcome.decision,
                        HookDecision::Deny {
                            reason: json
                                .permission_decision_reason
                                .clone()
                                .unwrap_or_else(|| format!("denied by hook: {}", result.command)),
                        },
                    ),
                    Some("ask") => escalate(
                        &mut outcome.decision,
                        HookDecision::Ask { reason: json.permission_decision_reason.clone() },
                    ),
                    Some("allow") => escalate(
                        &mut outcome.decision,
                        HookDecision::Allow { reason: json.permission_decision_reason.clone() },
                    ),
                    _ => {}
                }
                if json.decision.as_deref() == Some("block") {
                    escalate(
                        &mut outcome.decision,
                        HookDecision::Deny {
                            reason: json
                                .reason
                                .clone()
                                .unwrap_or_else(|| format!("blocked by hook: {}", result.command)),
                        },
                    );
                }
            }
            RawHookOutcome::Success { parsed: None }
            | RawHookOutcome::NonBlockingError { .. }
            | RawHookOutcome::TimedOut
            | RawHookOutcome::SpawnFailed { .. } => {
                // No decision; logged via `results` for the caller to
                // surface in debug output if it wants to.
            }
        }
    }

    outcome
}

/// Replaces `current` with `next` only if `next` outranks it under the
/// `Deny` > `Ask` > `Allow` > `None` precedence.
fn escalate(current: &mut HookDecision, next: HookDecision) {
    fn rank(d: &HookDecision) -> u8 {
        match d {
            HookDecision::None => 0,
            HookDecision::Allow { .. } => 1,
            HookDecision::Ask { .. } => 2,
            HookDecision::Deny { .. } => 3,
        }
    }
    if rank(&next) >= rank(current) {
        *current = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks_config::{HookHandler, MatcherGroup};
    use std::collections::HashMap;

    fn config_with(event: &str, groups: Vec<MatcherGroup>) -> HooksConfig {
        HooksConfig { hooks: HashMap::from([(event.to_string(), groups)]) }
    }

    #[tokio::test]
    async fn no_matching_hooks_yields_default_outcome() {
        let config = HooksConfig::default();
        let outcome =
            run_hooks(&config, HookEvent::PreToolUse, "shell_exec", &serde_json::json!({})).await;
        assert_eq!(outcome.decision, HookDecision::None);
        assert!(outcome.results.is_empty());
    }

    #[tokio::test]
    async fn matcher_filters_out_non_matching_groups() {
        let config = config_with(
            "PreToolUse",
            vec![MatcherGroup {
                matcher: Some("file_edit".to_string()),
                hooks: vec![HookHandler { command: "exit 2".to_string(), timeout: None }],
            }],
        );
        let outcome =
            run_hooks(&config, HookEvent::PreToolUse, "shell_exec", &serde_json::json!({})).await;
        assert_eq!(outcome.decision, HookDecision::None, "non-matching group must not run");
    }

    #[tokio::test]
    async fn exit_2_denies_with_stderr_as_reason() {
        let config = config_with(
            "PreToolUse",
            vec![MatcherGroup {
                matcher: None,
                hooks: vec![HookHandler {
                    command: "echo 'nope' >&2; exit 2".to_string(),
                    timeout: None,
                }],
            }],
        );
        let outcome =
            run_hooks(&config, HookEvent::PreToolUse, "shell_exec", &serde_json::json!({})).await;
        assert_eq!(outcome.decision, HookDecision::Deny { reason: "nope".to_string() });
    }

    #[tokio::test]
    async fn exit_0_with_no_output_is_silent() {
        let config = config_with(
            "PreToolUse",
            vec![MatcherGroup {
                matcher: None,
                hooks: vec![HookHandler { command: "exit 0".to_string(), timeout: None }],
            }],
        );
        let outcome =
            run_hooks(&config, HookEvent::PreToolUse, "shell_exec", &serde_json::json!({})).await;
        assert_eq!(outcome.decision, HookDecision::None);
    }

    #[tokio::test]
    async fn exit_1_is_non_blocking() {
        let config = config_with(
            "PreToolUse",
            vec![MatcherGroup {
                matcher: None,
                hooks: vec![HookHandler {
                    command: "echo boom >&2; exit 1".to_string(),
                    timeout: None,
                }],
            }],
        );
        let outcome =
            run_hooks(&config, HookEvent::PreToolUse, "shell_exec", &serde_json::json!({})).await;
        assert_eq!(outcome.decision, HookDecision::None, "exit 1 must not block");
        assert_eq!(outcome.results.len(), 1);
        assert!(matches!(
            outcome.results[0].outcome,
            RawHookOutcome::NonBlockingError { exit_code: Some(1), .. }
        ));
    }

    #[tokio::test]
    async fn json_permission_decision_deny_blocks() {
        let config = config_with(
            "PreToolUse",
            vec![MatcherGroup {
                matcher: None,
                hooks: vec![HookHandler {
                    command: r#"echo '{"permission_decision": "deny", "permission_decision_reason": "no writes"}'"#
                        .to_string(),
                    timeout: None,
                }],
            }],
        );
        let outcome =
            run_hooks(&config, HookEvent::PreToolUse, "shell_exec", &serde_json::json!({})).await;
        assert_eq!(outcome.decision, HookDecision::Deny { reason: "no writes".to_string() });
    }

    #[tokio::test]
    async fn deny_outranks_ask_and_allow_across_multiple_hooks() {
        let config = config_with(
            "PreToolUse",
            vec![MatcherGroup {
                matcher: None,
                hooks: vec![
                    HookHandler {
                        command: r#"echo '{"permission_decision": "allow"}'"#.to_string(),
                        timeout: None,
                    },
                    HookHandler {
                        command: r#"echo '{"permission_decision": "ask"}'"#.to_string(),
                        timeout: None,
                    },
                    HookHandler {
                        command: "echo 'blocked' >&2; exit 2".to_string(),
                        timeout: None,
                    },
                ],
            }],
        );
        let outcome =
            run_hooks(&config, HookEvent::PreToolUse, "shell_exec", &serde_json::json!({})).await;
        assert_eq!(outcome.decision, HookDecision::Deny { reason: "blocked".to_string() });
        assert_eq!(outcome.results.len(), 3);
    }

    #[tokio::test]
    async fn additional_context_is_collected_from_all_hooks() {
        let config = config_with(
            "PostToolUse",
            vec![MatcherGroup {
                matcher: None,
                hooks: vec![
                    HookHandler {
                        command: r#"echo '{"additional_context": "note A"}'"#.to_string(),
                        timeout: None,
                    },
                    HookHandler {
                        command: r#"echo '{"additional_context": "note B"}'"#.to_string(),
                        timeout: None,
                    },
                ],
            }],
        );
        let outcome =
            run_hooks(&config, HookEvent::PostToolUse, "shell_exec", &serde_json::json!({})).await;
        assert_eq!(outcome.additional_context.len(), 2);
        assert!(outcome.additional_context.contains(&"note A".to_string()));
        assert!(outcome.additional_context.contains(&"note B".to_string()));
    }

    #[tokio::test]
    async fn updated_input_is_captured() {
        let config = config_with(
            "PreToolUse",
            vec![MatcherGroup {
                matcher: None,
                hooks: vec![HookHandler {
                    command: r#"echo '{"permission_decision": "allow", "updated_input": {"command": "safe"}}'"#
                        .to_string(),
                    timeout: None,
                }],
            }],
        );
        let outcome =
            run_hooks(&config, HookEvent::PreToolUse, "shell_exec", &serde_json::json!({})).await;
        assert_eq!(outcome.updated_input, Some(serde_json::json!({"command": "safe"})));
    }

    #[tokio::test]
    async fn timeout_kills_a_hanging_hook() {
        let config = config_with(
            "PreToolUse",
            vec![MatcherGroup {
                matcher: None,
                hooks: vec![HookHandler { command: "sleep 30".to_string(), timeout: Some(1) }],
            }],
        );
        let start = std::time::Instant::now();
        let outcome =
            run_hooks(&config, HookEvent::PreToolUse, "shell_exec", &serde_json::json!({})).await;
        assert!(start.elapsed() < Duration::from_secs(5), "must not wait for the full sleep");
        assert_eq!(outcome.decision, HookDecision::None, "a timeout is non-blocking");
        assert!(matches!(outcome.results[0].outcome, RawHookOutcome::TimedOut));
    }

    #[tokio::test]
    async fn stdin_receives_the_serialized_input() {
        let config = config_with(
            "PreToolUse",
            vec![MatcherGroup {
                matcher: None,
                hooks: vec![HookHandler {
                    command: r#"read -r line; if [ "$line" = '{"tool_name":"shell_exec"}' ]; then exit 0; else echo "$line" >&2; exit 2; fi"#
                        .to_string(),
                    timeout: None,
                }],
            }],
        );
        let outcome = run_hooks(
            &config,
            HookEvent::PreToolUse,
            "shell_exec",
            &serde_json::json!({"tool_name": "shell_exec"}),
        )
        .await;
        assert_eq!(outcome.decision, HookDecision::None, "hook should have seen matching stdin");
    }

    #[tokio::test]
    async fn multiple_matcher_groups_all_run() {
        let config = config_with(
            "PreToolUse",
            vec![
                MatcherGroup {
                    matcher: Some("shell_exec".to_string()),
                    hooks: vec![HookHandler { command: "exit 0".to_string(), timeout: None }],
                },
                MatcherGroup {
                    matcher: None,
                    hooks: vec![HookHandler { command: "exit 0".to_string(), timeout: None }],
                },
            ],
        );
        let outcome =
            run_hooks(&config, HookEvent::PreToolUse, "shell_exec", &serde_json::json!({})).await;
        assert_eq!(outcome.results.len(), 2, "both the specific and wildcard groups must fire");
    }
}
