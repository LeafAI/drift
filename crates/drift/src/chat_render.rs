//! Renders ACP `SessionNotification`s as plain terminal text for chat mode,
//! in place of the JSON-RPC serialization the ACP transport performs.

use crate::acp_server::format_token_count;
use agent_client_protocol::schema::{
    ContentBlock, ContentChunk, SessionNotification, SessionUpdate, TextContent, ToolCall,
    ToolCallStatus, ToolCallUpdate, UsageUpdate,
};

fn text_of(chunk: &ContentChunk) -> String {
    match &chunk.content {
        ContentBlock::Text(TextContent { text, .. }) => text.clone(),
        _ => String::new(),
    }
}

/// Maps one `SessionNotification` to the line(s) chat mode prints for it.
/// Returns `None` for variants chat mode doesn't render (command-list
/// updates are static and known at compile time via
/// `crate::slash::command_specs()`, so they need no rendering).
pub fn render_notification(notification: &SessionNotification) -> Option<String> {
    match &notification.update {
        SessionUpdate::AgentMessageChunk(chunk) => Some(text_of(chunk)),
        SessionUpdate::AgentThoughtChunk(chunk) => {
            let text = text_of(chunk);
            if text.is_empty() { None } else { Some(format!("💭 thinking: {text}")) }
        }
        SessionUpdate::ToolCall(tc) => Some(render_tool_call_start(tc)),
        SessionUpdate::ToolCallUpdate(update) => Some(render_tool_call_update(update)),
        SessionUpdate::UsageUpdate(usage) => Some(render_usage_update(usage)),
        _ => None,
    }
}

fn render_usage_update(usage: &UsageUpdate) -> String {
    if usage.size == 0 {
        return format!("📊 context: {} tokens used", format_token_count(usage.used));
    }
    let pct = (usage.used * 100 / usage.size).min(100);
    format!(
        "📊 context: {} / {} ({pct}%)",
        format_token_count(usage.used),
        format_token_count(usage.size)
    )
}

fn render_tool_call_start(tc: &ToolCall) -> String {
    let args = serde_json::to_string(&tc.raw_input).unwrap_or_default();
    format!("🔧 running {}({})", tc.title, args)
}

fn render_tool_call_update(update: &ToolCallUpdate) -> String {
    let name_or_id = update.tool_call_id.0.to_string();
    match update.fields.status {
        Some(ToolCallStatus::Completed) => format!("✅ {name_or_id}"),
        Some(ToolCallStatus::Failed) => format!("❌ {name_or_id}"),
        _ => format!("⏳ {name_or_id} (in progress)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::{SessionId, ToolCallUpdateFields, ToolKind};

    fn text_chunk(text: &str) -> ContentChunk {
        ContentChunk::new(ContentBlock::Text(TextContent::new(text.to_string())))
    }

    fn notif(update: SessionUpdate) -> SessionNotification {
        SessionNotification::new(SessionId::new("test-session".to_string()), update)
    }

    #[test]
    fn renders_agent_message_chunk_as_plain_text() {
        let n = notif(SessionUpdate::AgentMessageChunk(text_chunk("Hello there")));
        assert_eq!(render_notification(&n), Some("Hello there".to_string()));
    }

    #[test]
    fn renders_agent_thought_chunk_with_prefix() {
        let n = notif(SessionUpdate::AgentThoughtChunk(text_chunk("pondering")));
        assert_eq!(render_notification(&n), Some("💭 thinking: pondering".to_string()));
    }

    #[test]
    fn empty_thought_chunk_renders_nothing() {
        let n = notif(SessionUpdate::AgentThoughtChunk(text_chunk("")));
        assert_eq!(render_notification(&n), None);
    }

    #[test]
    fn renders_tool_call_start_with_name_and_args() {
        let tc = ToolCall::new("call-1", "file_read")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::InProgress)
            .raw_input(serde_json::json!({"path": "/tmp/x"}));
        let n = notif(SessionUpdate::ToolCall(tc));
        let rendered = render_notification(&n).unwrap();
        assert!(rendered.starts_with("🔧 running file_read("));
        assert!(rendered.contains("/tmp/x"));
    }

    #[test]
    fn renders_completed_tool_call_update_with_checkmark() {
        let fields = ToolCallUpdateFields::new().status(ToolCallStatus::Completed);
        let update = ToolCallUpdate::new("call-1", fields);
        let n = notif(SessionUpdate::ToolCallUpdate(update));
        assert_eq!(render_notification(&n), Some("✅ call-1".to_string()));
    }

    #[test]
    fn renders_failed_tool_call_update_with_cross() {
        let fields = ToolCallUpdateFields::new().status(ToolCallStatus::Failed);
        let update = ToolCallUpdate::new("call-1", fields);
        let n = notif(SessionUpdate::ToolCallUpdate(update));
        assert_eq!(render_notification(&n), Some("❌ call-1".to_string()));
    }

    #[test]
    fn renders_usage_update_with_percentage_when_size_known() {
        let n = notif(SessionUpdate::UsageUpdate(UsageUpdate::new(1_200, 128_000)));
        assert_eq!(render_notification(&n), Some("📊 context: 1.2K / 128K (0%)".to_string()));
    }

    #[test]
    fn renders_usage_update_without_percentage_when_size_unknown() {
        let n = notif(SessionUpdate::UsageUpdate(UsageUpdate::new(512, 0)));
        assert_eq!(render_notification(&n), Some("📊 context: 512 tokens used".to_string()));
    }

    #[test]
    fn renders_usage_update_percentage_clamped_to_100() {
        let n = notif(SessionUpdate::UsageUpdate(UsageUpdate::new(200_000, 128_000)));
        assert_eq!(render_notification(&n), Some("📊 context: 200K / 128K (100%)".to_string()));
    }
}
