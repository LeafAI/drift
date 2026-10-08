//! Renders ACP `SessionNotification`s as plain terminal text for chat mode,
//! in place of the JSON-RPC serialization the ACP transport performs.

use crate::acp_server::format_token_count;
use crate::chat_color::{cyan, dim, green, red, yellow};
use agent_client_protocol::schema::v1::{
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
pub fn render_notification(notification: &SessionNotification, use_color: bool) -> Option<String> {
    match &notification.update {
        SessionUpdate::AgentMessageChunk(chunk) => Some(text_of(chunk)),
        SessionUpdate::AgentThoughtChunk(chunk) => {
            let text = text_of(chunk);
            if text.is_empty() {
                None
            } else {
                Some(dim(use_color, &format!("💭 thinking: {text}")))
            }
        }
        SessionUpdate::ToolCall(tc) => Some(render_tool_call_start(tc, use_color)),
        SessionUpdate::ToolCallUpdate(update) => Some(render_tool_call_update(update, use_color)),
        SessionUpdate::UsageUpdate(usage) => Some(render_usage_update(usage, use_color)),
        _ => None,
    }
}

fn render_usage_update(usage: &UsageUpdate, use_color: bool) -> String {
    let used = format_token_count(usage.used);

    // Enhanced format with per-turn breakdown when meta is available.
    if let Some(ref meta) = usage.meta {
        let input = meta.get("inputHuman").and_then(|v| v.as_str()).unwrap_or("?");
        let output = meta.get("outputHuman").and_then(|v| v.as_str()).unwrap_or("?");
        let cache_new = meta
            .get("cacheNew")
            .and_then(|v| v.as_u64())
            .map(format_token_count)
            .unwrap_or_else(|| "?".to_string());
        let cache_read = meta
            .get("cacheRead")
            .and_then(|v| v.as_u64())
            .map(format_token_count)
            .unwrap_or_else(|| "?".to_string());
        let model = meta.get("model").and_then(|v| v.as_str()).unwrap_or("");

        let ctx_pct = (usage.used * 100).checked_div(usage.size);
        let ctx_part = match ctx_pct {
            None => format!("{used} ctx"),
            Some(pct) => {
                format!("{used} / {} ({}%)", format_token_count(usage.size), pct.min(100))
            }
        };

        let line = format!(
            "📊 {model} {input} in · {output} out | cache +{cache_new} new · {cache_read} hit | {ctx_part}"
        );

        let at_limit = ctx_pct.is_some_and(|pct| pct >= 90);
        return if at_limit { red(use_color, &line) } else { dim(use_color, &line) };
    }

    // Legacy format (no meta available).
    if usage.size == 0 {
        return dim(use_color, &format!("📊 context: {used} tokens used"));
    }
    let pct = (usage.used * 100 / usage.size).min(100);
    let line = format!("📊 context: {used} / {} ({pct}%)", format_token_count(usage.size));
    if pct >= 90 { red(use_color, &line) } else { dim(use_color, &line) }
}

fn render_tool_call_start(tc: &ToolCall, use_color: bool) -> String {
    let args = serde_json::to_string(&tc.raw_input).unwrap_or_default();
    cyan(use_color, &format!("🔧 running {}({})", tc.title, args))
}

fn render_tool_call_update(update: &ToolCallUpdate, use_color: bool) -> String {
    let label = update.fields.title.as_deref().unwrap_or(update.tool_call_id.0.as_ref());
    match update.fields.status {
        Some(ToolCallStatus::Completed) => green(use_color, &format!("✅ {label}")),
        Some(ToolCallStatus::Failed) => red(use_color, &format!("❌ {label}")),
        _ => yellow(use_color, &format!("⏳ {label} (in progress)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::v1::{SessionId, ToolCallUpdateFields, ToolKind};

    fn text_chunk(text: &str) -> ContentChunk {
        ContentChunk::new(ContentBlock::Text(TextContent::new(text.to_string())))
    }

    fn notif(update: SessionUpdate) -> SessionNotification {
        SessionNotification::new(SessionId::new("test-session".to_string()), update)
    }

    #[test]
    fn renders_agent_message_chunk_as_plain_text() {
        let n = notif(SessionUpdate::AgentMessageChunk(text_chunk("Hello there")));
        assert_eq!(render_notification(&n, false), Some("Hello there".to_string()));
    }

    #[test]
    fn renders_agent_thought_chunk_with_prefix() {
        let n = notif(SessionUpdate::AgentThoughtChunk(text_chunk("pondering")));
        assert_eq!(render_notification(&n, false), Some("💭 thinking: pondering".to_string()));
    }

    #[test]
    fn empty_thought_chunk_renders_nothing() {
        let n = notif(SessionUpdate::AgentThoughtChunk(text_chunk("")));
        assert_eq!(render_notification(&n, false), None);
    }

    #[test]
    fn renders_tool_call_start_with_name_and_args() {
        let tc = ToolCall::new("call-1", "file_read")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::InProgress)
            .raw_input(serde_json::json!({"path": "/tmp/x"}));
        let n = notif(SessionUpdate::ToolCall(tc));
        let rendered = render_notification(&n, false).unwrap();
        assert!(rendered.starts_with("🔧 running file_read("));
        assert!(rendered.contains("/tmp/x"));
    }

    #[test]
    fn renders_completed_tool_call_update_with_checkmark() {
        let fields = ToolCallUpdateFields::new().status(ToolCallStatus::Completed);
        let update = ToolCallUpdate::new("call-1", fields);
        let n = notif(SessionUpdate::ToolCallUpdate(update));
        assert_eq!(render_notification(&n, false), Some("✅ call-1".to_string()));
    }

    #[test]
    fn a_tool_call_update_carrying_a_diff_renders_exactly_like_one_without() {
        // Chat mode shows a tool call as one status line. A `diff` content block
        // (added so editors can render file changes) must not make the terminal
        // print the file text, or print the call twice.
        use agent_client_protocol::schema::v1::{
            Content, ContentBlock, Diff, TextContent, ToolCallContent,
        };
        let plain =
            ToolCallUpdateFields::new().status(ToolCallStatus::Completed).title("file_write");
        let with_diff = ToolCallUpdateFields::new()
            .status(ToolCallStatus::Completed)
            .title("file_write")
            .content(vec![
                ToolCallContent::Diff(
                    Diff::new("/p/f.rs", "SECRET NEW TEXT").old_text("SECRET OLD TEXT"),
                ),
                ToolCallContent::Content(Content::new(ContentBlock::Text(TextContent::new("{}")))),
            ]);
        let a = render_notification(
            &notif(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new("c", plain))),
            false,
        );
        let b = render_notification(
            &notif(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new("c", with_diff))),
            false,
        );
        assert_eq!(a, b);
        let rendered = b.unwrap();
        assert!(!rendered.contains("SECRET"), "file text leaked into the terminal: {rendered}");
        assert_eq!(rendered.matches("file_write").count(), 1, "printed more than once: {rendered}");
    }

    #[test]
    fn renders_failed_tool_call_update_with_cross() {
        let fields = ToolCallUpdateFields::new().status(ToolCallStatus::Failed);
        let update = ToolCallUpdate::new("call-1", fields);
        let n = notif(SessionUpdate::ToolCallUpdate(update));
        assert_eq!(render_notification(&n, false), Some("❌ call-1".to_string()));
    }

    #[test]
    fn renders_usage_update_with_percentage_when_size_known() {
        let n = notif(SessionUpdate::UsageUpdate(UsageUpdate::new(1_200, 128_000)));
        assert_eq!(
            render_notification(&n, false),
            Some("📊 context: 1.2K / 128K (0%)".to_string())
        );
    }

    #[test]
    fn renders_usage_update_without_percentage_when_size_unknown() {
        let n = notif(SessionUpdate::UsageUpdate(UsageUpdate::new(512, 0)));
        assert_eq!(render_notification(&n, false), Some("📊 context: 512 tokens used".to_string()));
    }

    #[test]
    fn renders_usage_update_percentage_clamped_to_100() {
        let n = notif(SessionUpdate::UsageUpdate(UsageUpdate::new(200_000, 128_000)));
        assert_eq!(
            render_notification(&n, false),
            Some("📊 context: 200K / 128K (100%)".to_string())
        );
    }

    #[test]
    fn renders_usage_update_in_red_when_pct_at_least_90() {
        let n = notif(SessionUpdate::UsageUpdate(UsageUpdate::new(115_200, 128_000)));
        let rendered = render_notification(&n, true).unwrap();
        assert!(rendered.starts_with("\x1b[31m"));
        assert!(rendered.ends_with("\x1b[0m"));
    }

    #[test]
    fn renders_tool_call_start_in_cyan_when_color_enabled() {
        let tc = ToolCall::new("call-1", "file_read").kind(ToolKind::Read);
        let n = notif(SessionUpdate::ToolCall(tc));
        let rendered = render_notification(&n, true).unwrap();
        assert!(rendered.starts_with("\x1b[36m"));
        assert!(rendered.ends_with("\x1b[0m"));
    }

    #[test]
    fn plain_message_chunk_never_gets_colored() {
        let n = notif(SessionUpdate::AgentMessageChunk(text_chunk("Hello there")));
        assert_eq!(render_notification(&n, true), Some("Hello there".to_string()));
    }
}
