//! Shared `!<command>` shell-escape parsing, plus the ACP-mode execution
//! path.
//!
//! Chat mode's own execution (`chat::run_shell_escape`) inherits the
//! terminal's stdio directly and is unaffected by anything in this module —
//! it keeps using [`parse_shell_escape`] from here, but has no ACP
//! connection to stream output to and no tool-call framing to build, so its
//! own spawn/wait/kill logic stays in `chat.rs`. This module exists for the
//! ACP transport specifically, where there is no terminal to inherit: the
//! child's stdout/stderr must be captured and streamed back to the client as
//! `session/update` notifications instead.

use crate::acp_server::{
    AcpServer, CancelToken, ServerState, acp_tool_call_id, broadcast_session_update,
    create_text_content_block, map_tool_kind, tool_call_meta,
};
use agent_client_protocol::schema::v1::{
    Content as AcpContent, ContentChunk, SessionUpdate, ToolCall as AcpToolCall, ToolCallContent,
    ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};
use drift_core::SessionId as DriftSessionId;
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;

/// The synthetic tool name reported to the client for a `!<command>`
/// escape's `ToolCall`/`ToolCallUpdate` pair, so a client rendering tool
/// activity can recognize and label it distinctly from a real model-invoked
/// `shell_exec` tool call.
pub(crate) const SHELL_ESCAPE_TOOL_NAME: &str = "shell_escape";

/// Recognizes a `!<command>` line, returning the command text (trimmed,
/// possibly empty). Returns `None` for anything not starting with `!`.
/// Shared verbatim between chat mode and ACP mode so both transports agree
/// on exactly what counts as a shell escape.
pub fn parse_shell_escape(trimmed: &str) -> Option<&str> {
    trimmed.strip_prefix('!').map(str::trim)
}

/// Runs a `!<command>` escape for the ACP transport: spawns the command
/// directly via `sh -c` in the session's own cwd, bypassing the LLM/tool
/// loop and its permission prompt entirely (the human typed it themselves
/// over their own connection). Unlike chat mode, there is no terminal to
/// inherit stdio from, so output is captured and streamed back as an
/// `AgentMessageChunk` plus a `ToolCall`/`ToolCallUpdate` pair (kind
/// `Execute`) so ACP clients can render it like other tool activity.
///
/// Cancellation is driven by racing the child's wait against
/// `cancel_token`: a `session/cancel` (or a preempting `session/prompt`,
/// which cancels any turn already in flight — see `handle_prompt_request`)
/// kills the child's whole process group, mirroring `shell_exec`'s own
/// timeout-kill behavior and chat mode's Ctrl-C handling.
pub(crate) async fn run_shell_escape_acp(
    state: &ServerState,
    session_id: &DriftSessionId,
    raw_id: &str,
    command: &str,
    cancel_token: &CancelToken,
) {
    let ctx = AcpServer::make_session_context(state, session_id).await;
    let call_id = format!("shell-escape-{}", uuid::Uuid::new_v4());
    let acp_call = AcpToolCall::new(
        acp_tool_call_id(&Some(call_id.clone()), SHELL_ESCAPE_TOOL_NAME),
        format!("! {command}"),
    )
    .kind(map_tool_kind("shell_exec"))
    .status(ToolCallStatus::InProgress)
    .raw_input(serde_json::json!({ "command": command }))
    .meta(tool_call_meta(SHELL_ESCAPE_TOOL_NAME));
    broadcast_session_update(state, raw_id, SessionUpdate::ToolCall(acp_call)).await;

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(command)
        .current_dir(&ctx.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(ref path) = ctx.path_override {
        cmd.env("PATH", path);
    }
    cmd.envs(ctx.env().iter().map(|(k, v)| (k, v)));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let outcome = format!("Failed to spawn command: {e}");
            send_shell_escape_completion(state, raw_id, &call_id, true, &outcome, None).await;
            return;
        }
    };

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stdout_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let pid = child.id();
    // Pinned rather than handed straight to `select!` so the same handle can
    // be awaited a second time (post-kill, to reap the now-dead child) from
    // inside the cancellation arm below -- `select!` normally takes
    // ownership of each branch's future for the macro's own internal state,
    // which would make a second `.await` on it from within a branch body a
    // use-after-move.
    let mut wait = std::pin::pin!(tokio::task::spawn_blocking(move || child.wait()));
    let status = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => {
            kill_process_group(pid);
            // Reap the now-killed child so its blocking `wait()` call
            // actually returns instead of leaking the spawned thread.
            wait.as_mut().await
        }
        status = wait.as_mut() => status,
    };
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    let output = format_shell_escape_output(&stdout, &stderr);
    if cancel_token.is_cancelled() {
        send_shell_escape_completion(state, raw_id, &call_id, true, "cancelled", Some(output))
            .await;
        return;
    }
    match status {
        Ok(Ok(s)) if s.success() => {
            send_shell_escape_completion(
                state,
                raw_id,
                &call_id,
                false,
                "command completed",
                Some(output),
            )
            .await;
        }
        Ok(Ok(s)) => {
            let summary = format!("command exited: {}", describe_exit(&s));
            send_shell_escape_completion(state, raw_id, &call_id, true, &summary, Some(output))
                .await;
        }
        Ok(Err(e)) => {
            let summary = format!("failed to wait for command: {e}");
            send_shell_escape_completion(state, raw_id, &call_id, true, &summary, Some(output))
                .await;
        }
        Err(e) => {
            let summary = format!("internal error waiting for command: {e}");
            send_shell_escape_completion(state, raw_id, &call_id, true, &summary, Some(output))
                .await;
        }
    }
}

/// Kills a `!<command>` child's process group (unix) or best-effort no-op
/// (elsewhere — Windows has no direct process-group-by-pid kill from a bare
/// pid without also holding the `Child` handle, which has already been
/// moved into the blocking wait task by the time cancellation can race it).
pub(crate) fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    {
        drift_tools::process_group::kill_process_group(pid);
    }
    #[cfg(not(unix))]
    {
        let _ = std::process::Command::new("taskkill")
            .arg("/PID")
            .arg(pid.to_string())
            .arg("/F")
            .status();
    }
}

/// Formats captured stdout/stderr into one display string for the
/// completion message and `ToolCallUpdate` content, matching `shell_exec`
/// tool's own combined-output shape closely enough to be familiar.
fn format_shell_escape_output(stdout: &[u8], stderr: &[u8]) -> String {
    let stdout = String::from_utf8_lossy(stdout);
    let stderr = String::from_utf8_lossy(stderr);
    match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.into_owned(),
        (true, false) => stderr.into_owned(),
        (false, false) => format!("{stdout}\n--- stderr ---\n{stderr}"),
    }
}

/// Sends the final `AgentMessageChunk` + `ToolCallUpdate` pair reporting a
/// `!<command>` escape's outcome. `output`, when present, is included as the
/// tool call's content/raw_output; the completion `summary` is always shown
/// as a short message chunk (mirroring chat mode's ✅/❌ line).
async fn send_shell_escape_completion(
    state: &ServerState,
    raw_id: &str,
    call_id: &str,
    is_error: bool,
    summary: &str,
    output: Option<String>,
) {
    let icon = if is_error { "❌" } else { "✅" };
    broadcast_session_update(
        state,
        raw_id,
        SessionUpdate::AgentMessageChunk(ContentChunk::new(create_text_content_block(format!(
            "{icon} {summary}"
        )))),
    )
    .await;

    let status = if is_error { ToolCallStatus::Failed } else { ToolCallStatus::Completed };
    let output_value = serde_json::json!({ "output": output.clone().unwrap_or_default() });
    let content = vec![ToolCallContent::Content(AcpContent::new(create_text_content_block(
        output.unwrap_or_else(|| summary.to_string()),
    )))];
    let fields = ToolCallUpdateFields::new()
        .status(status)
        .title(format!("! {summary}"))
        .content(content)
        .raw_output(output_value);
    let update = ToolCallUpdate::new(
        acp_tool_call_id(&Some(call_id.to_string()), SHELL_ESCAPE_TOOL_NAME),
        fields,
    )
    .meta(tool_call_meta(SHELL_ESCAPE_TOOL_NAME));
    broadcast_session_update(state, raw_id, SessionUpdate::ToolCallUpdate(update)).await;
}

/// Describes an `ExitStatus` as `code N` or (unix only) `signal N`. Mirrors
/// `chat.rs`'s own `describe_exit` exactly (kept as a separate copy rather
/// than shared, since `chat.rs`'s version operates on
/// `tokio::process`'s `ExitStatus` in an async context while this one runs
/// inside a `spawn_blocking` closure on `std::process`'s type — both types
/// happen to be the same underlying `std::process::ExitStatus`, but sharing
/// would need to thread the function across a module boundary for two
/// nearly-trivial lines).
fn describe_exit(status: &std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("code {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return format!("signal {sig}");
        }
    }
    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_shell_escape_recognizes_bare_and_argumented_forms() {
        assert_eq!(parse_shell_escape("!"), Some(""));
        assert_eq!(parse_shell_escape("!echo hi"), Some("echo hi"));
        assert_eq!(parse_shell_escape("!   echo hi  "), Some("echo hi"));
        assert_eq!(parse_shell_escape("! "), Some(""));
    }

    #[test]
    fn parse_shell_escape_rejects_non_shell_lines() {
        assert_eq!(parse_shell_escape("hello"), None);
        assert_eq!(parse_shell_escape("/compact"), None);
    }

    #[test]
    fn format_shell_escape_output_combines_stdout_and_stderr() {
        let out = format_shell_escape_output(b"out\n", b"err\n");
        assert!(out.contains("out"));
        assert!(out.contains("--- stderr ---"));
        assert!(out.contains("err"));
    }

    #[test]
    fn format_shell_escape_output_stdout_only() {
        let out = format_shell_escape_output(b"just stdout\n", b"");
        assert_eq!(out, "just stdout\n");
    }

    #[test]
    fn format_shell_escape_output_empty_when_both_blank() {
        assert_eq!(format_shell_escape_output(b"", b""), "");
    }

    #[test]
    fn describes_exit_code() {
        let status = std::process::Command::new("sh").arg("-c").arg("exit 3").status().unwrap();
        assert_eq!(describe_exit(&status), "code 3");
    }

    #[cfg(unix)]
    #[test]
    fn describes_exit_signal() {
        let status =
            std::process::Command::new("sh").arg("-c").arg("kill -TERM $$").status().unwrap();
        assert_eq!(describe_exit(&status), "signal 15");
    }
}
