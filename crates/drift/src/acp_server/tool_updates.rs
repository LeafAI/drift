//! Tell clients about tool calls.

use super::*;

/// Maps a provider tool name to an ACP [`ToolKind`](AcpToolKind) so clients can
/// pick an appropriate icon. Falls back to `Other` for unrecognized names.
pub(crate) fn map_tool_kind(name: &str) -> AcpToolKind {
    let n = name.to_lowercase();
    if n.contains("read") || n.contains("cat") || n.contains("view") {
        AcpToolKind::Read
    } else if n.contains("write")
        || n.contains("edit")
        || n.contains("create")
        || n.contains("append")
    {
        AcpToolKind::Edit
    } else if n.contains("delete") || n.contains("remove") || n.contains("rm") {
        AcpToolKind::Delete
    } else if n.contains("move") || n.contains("rename") {
        AcpToolKind::Move
    } else if n.contains("search") || n.contains("grep") || n.contains("find") || n.contains("glob")
    {
        AcpToolKind::Search
    } else if n.contains("exec")
        || n.contains("run")
        || n.contains("bash")
        || n.contains("shell")
        || n.contains("command")
    {
        AcpToolKind::Execute
    } else if n.contains("fetch") || n.contains("http") || n.contains("web") || n.contains("curl") {
        AcpToolKind::Fetch
    } else {
        AcpToolKind::Other
    }
}

/// Derives a stable ACP tool-call id. Uses the provider-assigned id when
/// present, otherwise falls back to the tool name so the `tool_call_update`
/// can still correlate with its originating `tool_call`.
pub(crate) fn acp_tool_call_id(id: &Option<String>, name: &str) -> ToolCallId {
    ToolCallId::new(id.clone().unwrap_or_else(|| name.to_string()))
}

/// Marks a replayed message chunk with when its message was recorded.
pub(super) fn stamped(
    mut update: SessionUpdate,
    at: Option<&chrono::DateTime<chrono::Utc>>,
) -> SessionUpdate {
    if let (
        Some(at),
        SessionUpdate::UserMessageChunk(chunk)
        | SessionUpdate::AgentMessageChunk(chunk)
        | SessionUpdate::AgentThoughtChunk(chunk),
    ) = (at, &mut update)
    {
        chunk.meta.get_or_insert_default().insert(
            crate::session_history::TIMESTAMP_META_KEY.to_string(),
            serde_json::Value::String(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        );
    }
    update
}

/// Builds a `_meta` map carrying the tool's raw name under `toolName`. ACP's
/// `ToolCall`/`ToolCallUpdate` only has a human-oriented `title` (which
/// `send_tool_call_started`/`send_tool_call_completed` set to the same
/// string) -- there is no dedicated structured field for the original,
/// machine-stable tool name, so clients that need to key off it exactly
/// (rather than parse `title`) can read it from `_meta` instead.
pub(crate) fn tool_call_meta(name: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut meta = serde_json::Map::new();
    meta.insert("toolName".into(), name.into());
    meta
}

/// Emits a `tool_call` session update announcing the start of a tool
/// invocation. No-op when no notification sink is wired.
pub(super) fn send_tool_call_started(
    session_id: &DriftSessionId,
    tc: &ToolCall,
    sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
) {
    send_tool_call_started_under(session_id, tc, None, sink);
}

/// `_meta` key naming the `code_exec` call a nested tool call was made from.
pub(crate) const PARENT_TOOL_CALL_META_KEY: &str = "parentToolCallId";

/// Like [`send_tool_call_started`], for a call a `code_exec` script made: `parent` is the script's
/// own tool-call id, carried in `_meta` so a client can show the call nested under it.
pub(crate) fn send_tool_call_started_under(
    session_id: &DriftSessionId,
    tc: &ToolCall,
    parent: Option<&str>,
    sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
) {
    let Some(sink) = sink else { return };
    let mut meta = tool_call_meta(&tc.name);
    if let Some(parent) = parent {
        meta.insert(PARENT_TOOL_CALL_META_KEY.into(), parent.into());
    }
    let acp_call = AcpToolCall::new(acp_tool_call_id(&tc.id, &tc.name), tc.name.clone())
        .kind(map_tool_kind(&tc.name))
        .status(ToolCallStatus::InProgress)
        .raw_input(tc.arguments.clone())
        .meta(meta);
    let notification = SessionNotification::new(
        SessionId::new(session_id.0.clone()),
        SessionUpdate::ToolCall(acp_call),
    );
    let _ = sink.send(notification);
}

/// Emits a `tool_call_update` session update reporting the outcome of a tool
/// invocation. No-op when no notification sink is wired.
///
/// `change` is the file change the call made, if it made one. It is shown
/// *beside* the result text -- a `diff` content block ahead of it, or `_meta`
/// naming the sizes when the change was too large to send -- and never alters
/// `raw_output`, which is what the model was given.
pub(super) fn send_tool_call_completed(
    session_id: &DriftSessionId,
    result: &ToolResult,
    change: Option<&drift_tools::ChangeReport>,
    sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
) {
    send_tool_call_completed_under(session_id, result, change, None, sink);
}

/// Like [`send_tool_call_completed`], for a call a `code_exec` script made.
pub(crate) fn send_tool_call_completed_under(
    session_id: &DriftSessionId,
    result: &ToolResult,
    change: Option<&drift_tools::ChangeReport>,
    parent: Option<&str>,
    sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
) {
    let Some(sink) = sink else { return };
    let mut update = completed_tool_call_update(result, change);
    if let Some(parent) = parent {
        let mut meta = update.meta.take().unwrap_or_default();
        meta.insert(PARENT_TOOL_CALL_META_KEY.into(), parent.into());
        update = update.meta(meta);
    }
    let notification = SessionNotification::new(
        SessionId::new(session_id.0.clone()),
        SessionUpdate::ToolCallUpdate(update),
    );
    let _ = sink.send(notification);
}

/// Builds the completed `tool_call_update` for `result`; see
/// [`send_tool_call_completed`].
pub(super) fn completed_tool_call_update(
    result: &ToolResult,
    change: Option<&drift_tools::ChangeReport>,
) -> ToolCallUpdate {
    let status = if result.is_error { ToolCallStatus::Failed } else { ToolCallStatus::Completed };
    let mut content = Vec::with_capacity(2);
    // A failed call changed nothing, so a diff on it would be a lie.
    let change = change.filter(|_| !result.is_error);
    if let Some(diff) = change.and_then(crate::tool_diff::diff_content) {
        content.push(diff);
    }
    content.push(ToolCallContent::Content(AcpContent::new(create_text_content_block(
        tool_result_text(&result.content),
    ))));
    let fields = ToolCallUpdateFields::new()
        .status(status)
        .title(result.name.clone())
        .content(content)
        .raw_output(result.content.clone());
    let mut meta = tool_call_meta(&result.name);
    if let Some(extra) = change.and_then(crate::tool_diff::diff_meta) {
        meta.extend(extra);
    }
    ToolCallUpdate::new(acp_tool_call_id(&result.id, &result.name), fields).meta(meta)
}
