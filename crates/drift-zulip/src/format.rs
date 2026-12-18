/// Summary row for a drift session displayed in the Zulip `control` topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub cwd: Option<String>,
    pub message_count: usize,
    pub updated_at: Option<String>,
    pub busy: bool,
    pub piped: bool,
}

/// Format the `list` / `sessions` table for Zulip Markdown.
pub fn format_session_list(sessions: &[SessionSummary]) -> String {
    if sessions.is_empty() {
        return "No sessions found.".to_string();
    }
    let mut out = String::from(
        "| Session ID | Title | Folder | Msgs | Updated | Status | Open |\n|---|---|---|---:|---|---|---|\n",
    );
    for s in sessions {
        let title = if s.title.trim().is_empty() {
            "Untitled"
        } else {
            s.title.trim()
        };
        let cwd = s
            .cwd
            .as_deref()
            .filter(|c| !c.trim().is_empty())
            .unwrap_or("-");
        let updated = s
            .updated_at
            .as_deref()
            .filter(|u| !u.trim().is_empty())
            .unwrap_or("-");
        let status = if s.busy { "busy" } else { "idle" };
        let open = if s.piped { "yes" } else { "no" };
        out.push_str(&format!(
            "| `{}` | {} | `{}` | {} | {} | {} | {} |\n",
            s.id, title, cwd, s.message_count, updated, status, open
        ));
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
    out.push_str("Reply with the option number or label.");
    out
}

/// Format a short help message for the `control` topic.
pub fn format_help() -> String {
    [
        "**drift-zulip commands:**",
        "- `list [dir]` — list sessions (sorted by last updated and message count; supports `~`)",
        "- `sessions` — list currently opened sessions",
        "- `open <session_id>` — load a session in its working folder and pipe to topic `<session_id>`",
        "- `new <cwd> [provider]` — create a new session in `<cwd>` (supports `~`), optionally using `[provider]`, and open it",
        "- `close <session_id>` — close/unload the session and stop forwarding",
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
        assert_eq!(format_session_list(&[]), "No sessions found.");
        let table = format_session_list(&[SessionSummary {
            id: "019a-full-id".to_string(),
            title: "Debug build".to_string(),
            cwd: Some("/Users/rick/src/drift".to_string()),
            message_count: 42,
            updated_at: Some("2026-12-17 15:48".to_string()),
            busy: true,
            piped: false,
        }]);
        assert!(table.contains("`019a-full-id`"));
        assert!(table.contains("Debug build"));
        assert!(table.contains("/Users/rick/src/drift"));
        assert!(table.contains("| 42 |"));
        assert!(table.contains("2026-12-17 15:48"));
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
