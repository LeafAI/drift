/// Summary row for a drift session displayed in the Zulip `control` topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub busy: bool,
    pub piped: bool,
}

/// Format the `list` / `sessions` table for Zulip Markdown.
pub fn format_session_list(sessions: &[SessionSummary]) -> String {
    if sessions.is_empty() {
        return "No active sessions.".to_string();
    }
    let mut out = String::from("| Session ID | Title | Status | Piped |\n|---|---|---|---|\n");
    for s in sessions {
        let title = if s.title.trim().is_empty() {
            "Untitled"
        } else {
            s.title.trim()
        };
        let status = if s.busy { "busy" } else { "idle" };
        let piped = if s.piped { "yes" } else { "no" };
        out.push_str(&format!("| `{}` | {} | {} | {} |\n", s.id, title, status, piped));
    }
    out
}

/// Format a tool call status update as a compact Zulip Markdown line.
pub fn format_tool_call(title: &str, status: &str) -> String {
    let icon = match status {
        "completed" => "✅",
        "failed" | "error" => "❌",
        "in_progress" | "running" => "⏳",
        _ => "🔧",
    };
    format!("\n{icon} `{}` ({status})\n", title.trim())
}

/// Format a pending approval prompt or `ask_user` question with numbered options.
pub fn format_approval_prompt(title: &str, options: &[String]) -> String {
    let mut out = format!("**Approval needed:** {title}\n");
    for (idx, opt) in options.iter().enumerate() {
        out.push_str(&format!("{}. `{}`\n", idx + 1, opt));
    }
    out.push_str("_Reply with the option number or label._");
    out
}

/// Format a short help message for the `control` topic.
pub fn format_help() -> String {
    [
        "**drift-zulip commands:**",
        "- `list` / `sessions` — list sessions with full IDs",
        "- `pipe <session_id>` — forward session updates to topic `<session_id>`",
        "- `unpipe <session_id>` / `close <session_id>` — stop forwarding",
        "- `piped` — list currently piped session IDs",
        "- `cancel <session_id>` — abort the session's active turn",
        "- `help` — show this message",
    ]
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_session_table_and_empty_state() {
        assert_eq!(format_session_list(&[]), "No active sessions.");
        let table = format_session_list(&[SessionSummary {
            id: "019a-full-id".to_string(),
            title: "Debug build".to_string(),
            busy: true,
            piped: false,
        }]);
        assert!(table.contains("`019a-full-id`"));
        assert!(table.contains("Debug build"));
        assert!(table.contains("busy"));
    }

    #[test]
    fn formats_tool_call_and_approval_prompt() {
        assert!(format_tool_call("shell", "completed").contains("✅"));
        let prompt = format_approval_prompt("Run tests?", &["allow_once".into(), "deny".into()]);
        assert!(prompt.contains("1. `allow_once`"));
        assert!(prompt.contains("2. `deny`"));
    }
}
