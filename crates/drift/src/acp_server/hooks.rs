//! Running the configured hooks around tools, prompts and sessions.

use super::*;

/// Builds the error text for a permission-denied tool result. When the user
/// supplied a reason (via the permission response `_meta`), it is quoted so the
/// model can adapt. `always` distinguishes a permanent denial (`Reject
/// always`, cached in the session overlay so retrying is pointless) from a
/// one-off `Reject once` (not cached — an otherwise-identical later call
/// could still be approved). Only the `always` messages tell the model not
/// to retry the exact operation; a `Reject once` never claims that, since
/// it isn't true.
pub(super) fn permission_denied_message(tool: &str, reason: Option<&str>, always: bool) -> String {
    match (reason, always) {
        (Some(reason), true) => format!(
            "permission denied for tool '{tool}' by user: \"{reason}\". \
             This permission is now denied for the rest of the session — do not \
             retry this exact operation; adjust your approach based on the user's reason \
             (a different target or a different tool may still be fine)."
        ),
        (Some(reason), false) => format!(
            "permission denied for tool '{tool}' by user this time: \"{reason}\". \
             This is a one-time denial, not a permanent block — adjust your approach \
             based on the user's reason before deciding whether to ask again."
        ),
        (None, true) => format!(
            "permission denied for tool '{tool}' by user, permanently for the rest of \
             this session. Do not retry this exact operation; reconsider your approach \
             (a different target or a different tool may still be fine)."
        ),
        (None, false) => format!(
            "permission denied for tool '{tool}' by user for this call only — not a \
             permanent block. Reconsider your approach before asking for this again."
        ),
    }
}

/// Builds the error text for a tool call blocked by a `PreToolUse` hook.
/// Mirrors [`permission_denied_message`]'s "adapt, don't retry" framing so
/// the model treats a hook veto the same way it treats a user's permanent
/// denial, without conflating the two message shapes (a hook block is never
/// described as coming "from the user").
pub(super) fn hook_denied_message(tool: &str, reason: &str) -> String {
    format!(
        "tool '{tool}' was blocked by a pre-tool-use hook: \"{reason}\". \
         Do not retry this exact operation; reconsider your approach based on \
         the hook's reason (a different target or a different tool may still be fine)."
    )
}

/// Builds the JSON payload sent to `PreToolUse` hooks on stdin: the common
/// fields every event carries (`session_id`, `cwd`, `hook_event_name`) plus
/// the per-event fields Claude Code documents for `PreToolUse`
/// (`tool_name`, `tool_input`, `tool_use_id`).
pub(super) fn pre_tool_use_input(
    ctx: &SessionContext,
    tool_name: &str,
    tool_input: &serde_json::Value,
    tool_use_id: &Option<String>,
) -> serde_json::Value {
    serde_json::json!({
        "session_id": ctx.session_id.0,
        "cwd": ctx.cwd.to_string_lossy(),
        "hook_event_name": HookEvent::PreToolUse.as_str(),
        "tool_name": tool_name,
        "tool_input": tool_input,
        "tool_use_id": tool_use_id,
    })
}

/// Runs the configured `PostToolUse` hooks for a completed (successful or
/// failed) tool call and folds any `additional_context` they return into the
/// result's content before it goes back to the model. A hook `deny`/`ask`
/// decision has no effect here -- `PostToolUse` fires after the call has
/// already executed, so there is nothing left to block; only
/// `additional_context` is meaningful post-hoc.
pub(super) async fn run_post_tool_use_hook(
    hooks: &drift_tools::hooks_config::HooksConfig,
    ctx: &SessionContext,
    tool_input: &serde_json::Value,
    result: ToolResult,
) -> ToolResult {
    let input = serde_json::json!({
        "session_id": ctx.session_id.0,
        "cwd": ctx.cwd.to_string_lossy(),
        "hook_event_name": HookEvent::PostToolUse.as_str(),
        "tool_name": result.name,
        "tool_input": tool_input,
        "tool_use_id": result.id,
        "tool_response": result.content,
        "is_error": result.is_error,
    });
    let outcome = drift_tools::hooks_engine::run_hooks_in(
        hooks,
        HookEvent::PostToolUse,
        &result.name,
        &input,
        ctx.path_override.as_deref(),
        ctx.env(),
    )
    .await;
    if outcome.additional_context.is_empty() {
        return result;
    }
    let extra = outcome.additional_context.join("\n");
    let content = match result.content {
        serde_json::Value::String(s) => {
            serde_json::Value::String(format!("{s}\n\n[hook context]\n{extra}"))
        }
        other => serde_json::json!({
            "result": other,
            "hook_context": extra,
        }),
    };
    ToolResult { content, ..result }
}

/// Builds the JSON payload sent to `SessionStart`/`SessionEnd`/
/// `UserPromptSubmit`/`Stop` hooks: the common fields every event carries.
/// These four events have no matcher concept (unlike `PreToolUse`/
/// `PostToolUse`'s tool name), so `run_hooks` is always called for them with
/// an empty matcher target, and per-event extra fields are merged in by the
/// caller via `extra`.
pub(super) fn lifecycle_hook_input(
    session_id: &DriftSessionId,
    cwd: &std::path::Path,
    event: HookEvent,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut input = serde_json::json!({
        "session_id": session_id.0,
        "cwd": cwd.to_string_lossy(),
        "hook_event_name": event.as_str(),
    });
    if let (Some(obj), Some(extra_obj)) = (input.as_object_mut(), extra.as_object()) {
        obj.extend(extra_obj.clone());
    }
    input
}

/// Fires `SessionStart` hooks for `session_id`, best-effort: failures and
/// non-`None` decisions are logged but never block session creation/restore
/// (unlike `PreToolUse`, there is no tool call here to deny -- a session
/// simply starting is not an action a hook can veto in v1).
pub(crate) async fn run_session_start_hook(
    hooks: &drift_tools::hooks_config::HooksConfig,
    session_id: &DriftSessionId,
    source: &str,
) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let input = lifecycle_hook_input(
        session_id,
        &cwd,
        HookEvent::SessionStart,
        serde_json::json!({ "source": source }),
    );
    let outcome = run_hooks(hooks, HookEvent::SessionStart, "", &input).await;
    if !matches!(outcome.decision, HookDecision::None) {
        tracing::debug!(
            "SessionStart hook returned {:?} for session {} (source={}); \
             SessionStart decisions are informational only in v1",
            outcome.decision,
            session_id.0,
            source
        );
    }
}

/// Fires `SessionEnd` hooks for `session_id`, best-effort: same
/// no-veto-power rationale as [`run_session_start_hook`] -- a session is
/// already closing by the time this runs.
pub(crate) async fn run_session_end_hook(
    hooks: &drift_tools::hooks_config::HooksConfig,
    session_id: &DriftSessionId,
    reason: &str,
) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let input = lifecycle_hook_input(
        session_id,
        &cwd,
        HookEvent::SessionEnd,
        serde_json::json!({ "reason": reason }),
    );
    run_hooks(hooks, HookEvent::SessionEnd, "", &input).await;
}

/// Fires `UserPromptSubmit` hooks before a prompt is added to the session's
/// history. Unlike `SessionStart`/`SessionEnd`, this *can* veto: a `Deny`
/// decision blocks the turn from ever starting (mirrors `PreToolUse`'s
/// blocking contract, applied to the user's message instead of a tool
/// call), returning the hook's reason as the turn's reply text. Any
/// `additional_context` is appended to the prompt text before it is used,
/// so hooks can inject context (e.g. current git branch, active ticket)
/// without the model needing to call a tool for it.
pub(crate) async fn run_user_prompt_submit_hook(
    hooks: &drift_tools::hooks_config::HooksConfig,
    session_id: &DriftSessionId,
    cwd: &std::path::Path,
    prompt: &str,
) -> Result<String, String> {
    let input = lifecycle_hook_input(
        session_id,
        cwd,
        HookEvent::UserPromptSubmit,
        serde_json::json!({ "prompt": prompt }),
    );
    let outcome = run_hooks(hooks, HookEvent::UserPromptSubmit, "", &input).await;
    if let HookDecision::Deny { reason } = outcome.decision {
        return Err(format!("prompt blocked by a user-prompt-submit hook: \"{reason}\""));
    }
    if outcome.additional_context.is_empty() {
        return Ok(prompt.to_string());
    }
    let extra = outcome.additional_context.join("\n");
    Ok(format!("{prompt}\n\n[hook context]\n{extra}"))
}

/// Fires `Stop` hooks when a turn would otherwise end (no more tool calls
/// queued). A `Deny` decision (mirrors Claude Code's exit-2/`block`
/// contract) means "don't stop yet": the caller should keep the turn going
/// by re-querying with the hook's reason as a fresh user message, the same
/// continuation mechanism `/nudge plan-not-empty` uses. Returns `Some(reason)`
/// to continue, `None` to let the turn end normally.
pub(super) async fn run_stop_hook(
    hooks: &drift_tools::hooks_config::HooksConfig,
    session_id: &DriftSessionId,
) -> Option<String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let input = lifecycle_hook_input(session_id, &cwd, HookEvent::Stop, serde_json::json!({}));
    let outcome = run_hooks(hooks, HookEvent::Stop, "", &input).await;
    match outcome.decision {
        HookDecision::Deny { reason } => Some(reason),
        _ => None,
    }
}
