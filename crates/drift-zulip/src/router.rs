use std::collections::HashSet;

/// Control commands accepted in the configured Zulip control topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlCommand {
    /// List sessions belonging to `dir` (supports `~` expansion).
    List { dir: Option<String> },
    /// Recently updated sessions across all projects or in one directory.
    ListRecent { dir: Option<String> },
    /// List currently opened/piped sessions.
    Sessions,
    /// Load/open a session within its working folder and pipe it to its topic.
    Open { session_id: String },
    /// Create a new session in the specified `cwd` (supports `~` expansion), optionally specifying a provider name.
    New { cwd: String, provider: Option<String> },
    /// Close/unload a specific session and stop forwarding.
    Close { session_id: String },
    /// Legacy alias for `Open`.
    Pipe { session_id: String },
    /// Legacy alias for `Close`.
    Unpipe { session_id: String },
    /// Legacy alias for `Sessions`.
    Piped,
    /// Abort the active turn for a session.
    Cancel { session_id: String },
    /// Show help message.
    Help,
    /// Unrecognized or malformed command.
    Unknown(String),
}

/// Result of routing an incoming Zulip stream message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutedMessage {
    Ignored,
    Control(ControlCommand),
    SessionInput { session_id: String, content: String },
}

/// Pure routing logic mapping Zulip `(sender_id, sender_email, topic, content)`
/// to bridge actions.
///
/// Session topics use the **full session ID** directly as the topic name.
#[derive(Debug, Clone)]
pub struct Router {
    bot_email: String,
    control_topic: String,
    allowed_user_ids: HashSet<u64>,
    allowed_users: HashSet<String>,
}

impl Router {
    pub fn new(
        bot_email: impl Into<String>,
        control_topic: impl Into<String>,
        allowed_users: HashSet<String>,
    ) -> Self {
        Self::with_user_ids(bot_email, control_topic, HashSet::new(), allowed_users)
    }

    pub fn with_user_ids(
        bot_email: impl Into<String>,
        control_topic: impl Into<String>,
        allowed_user_ids: HashSet<u64>,
        allowed_users: HashSet<String>,
    ) -> Self {
        Self {
            bot_email: bot_email.into().trim().to_ascii_lowercase(),
            control_topic: control_topic.into(),
            allowed_user_ids,
            allowed_users,
        }
    }

    fn is_allowed(&self, sender_id: u64, sender_email: &str) -> bool {
        if self.allowed_user_ids.is_empty() && self.allowed_users.is_empty() {
            return true;
        }
        if sender_id != 0 && self.allowed_user_ids.contains(&sender_id) {
            return true;
        }
        self.allowed_users.contains(sender_email)
    }

    pub fn route(&self, sender_email: &str, topic: &str, content: &str) -> RoutedMessage {
        self.route_with_sender_id(0, sender_email, topic, content)
    }

    pub fn route_with_sender_id(
        &self,
        sender_id: u64,
        sender_email: &str,
        topic: &str,
        content: &str,
    ) -> RoutedMessage {
        let sender = sender_email.trim().to_ascii_lowercase();
        if sender == self.bot_email {
            return RoutedMessage::Ignored;
        }
        if !self.is_allowed(sender_id, &sender) {
            return RoutedMessage::Ignored;
        }

        let trimmed = content.trim();
        if trimmed.is_empty() {
            return RoutedMessage::Ignored;
        }

        if topic == self.control_topic {
            return RoutedMessage::Control(parse_control_command(trimmed));
        }

        // Topic is the full session ID directly.
        let session_id = topic.trim();
        if session_id.is_empty() {
            return RoutedMessage::Ignored;
        }
        RoutedMessage::SessionInput {
            session_id: session_id.to_string(),
            content: trimmed.to_string(),
        }
    }
}

/// Expand a leading `~` or `~/` path using the `HOME` environment variable.
pub fn expand_tilde(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed == "~" {
        return std::env::var("HOME").unwrap_or_else(|_| trimmed.to_string());
    }
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Ok(home) = std::env::var("HOME")
    {
        return format!("{}/{}", home.trim_end_matches('/'), rest);
    }
    trimmed.to_string()
}

pub fn parse_control_command(input: &str) -> ControlCommand {
    let cleaned = strip_leading_mention(input.trim());
    let mut parts = cleaned.splitn(2, |c: char| c.is_whitespace());
    let Some(cmd) = parts.next() else {
        return ControlCommand::Help;
    };
    let rest = parts.next().map(str::trim).filter(|s| !s.is_empty());

    match cmd.to_ascii_lowercase().as_str() {
        "list" => {
            let args = rest.unwrap_or_default();
            // Only recognize a complete flag at either edge. Keep spaces in the path.
            let recent_dir = args
                .strip_prefix("--recent")
                .filter(|s| s.is_empty() || s.starts_with(char::is_whitespace))
                .or_else(|| {
                    args.strip_suffix("--recent").filter(|s| s.ends_with(char::is_whitespace))
                });
            match recent_dir {
                Some(dir) => ControlCommand::ListRecent {
                    dir: Some(dir.trim()).filter(|s| !s.is_empty()).map(str::to_string),
                },
                None => ControlCommand::List { dir: rest.map(str::to_string) },
            }
        }
        "sessions" | "piped" => ControlCommand::Sessions,
        "help" => ControlCommand::Help,
        "open" => match rest {
            Some(session_id) => ControlCommand::Open {
                session_id: session_id.split_whitespace().next().unwrap_or(session_id).to_string(),
            },
            None => ControlCommand::Unknown("usage: open <session_id>".to_string()),
        },
        "new" => match rest {
            Some(arg) => {
                let mut parts = arg.split_whitespace();
                let cwd = parts.next().unwrap_or(arg).to_string();
                let provider = parts.next().map(str::to_string);
                ControlCommand::New { cwd, provider }
            }
            None => ControlCommand::Unknown("usage: new <cwd> [provider]".to_string()),
        },
        "close" => match rest {
            Some(session_id) => ControlCommand::Close {
                session_id: session_id.split_whitespace().next().unwrap_or(session_id).to_string(),
            },
            None => ControlCommand::Unknown("usage: close <session_id>".to_string()),
        },
        "pipe" => match rest {
            Some(session_id) => ControlCommand::Pipe {
                session_id: session_id.split_whitespace().next().unwrap_or(session_id).to_string(),
            },
            None => ControlCommand::Unknown("usage: pipe <session_id>".to_string()),
        },
        "unpipe" => match rest {
            Some(session_id) => ControlCommand::Unpipe {
                session_id: session_id.split_whitespace().next().unwrap_or(session_id).to_string(),
            },
            None => ControlCommand::Unknown("usage: unpipe <session_id>".to_string()),
        },
        "cancel" => match rest {
            Some(session_id) => ControlCommand::Cancel {
                session_id: session_id.split_whitespace().next().unwrap_or(session_id).to_string(),
            },
            None => ControlCommand::Unknown("usage: cancel <session_id>".to_string()),
        },
        other => ControlCommand::Unknown(other.to_string()),
    }
}

fn strip_leading_mention(input: &str) -> &str {
    // Strip Zulip mention syntax like `@**drift-bot** list`
    if let Some(rest) = input.strip_prefix("@**")
        && let Some(idx) = rest.find("**")
    {
        return rest[idx + 2..].trim_start();
    }
    input
}

#[cfg(test)]
mod tests {
    use super::*;

    fn router() -> Router {
        let mut allowed = HashSet::new();
        allowed.insert("rick@example.com".to_string());
        Router::new("bot@example.com", "control", allowed)
    }

    #[test]
    fn ignores_bot_self_and_unauthorized_users() {
        let r = router();
        assert_eq!(r.route("bot@example.com", "control", "list"), RoutedMessage::Ignored);
        assert_eq!(r.route("stranger@example.com", "control", "list"), RoutedMessage::Ignored);
    }

    #[test]
    fn allows_configured_numeric_user_id_even_with_masked_email() {
        let mut ids = HashSet::new();
        ids.insert(1238818);
        let r = Router::with_user_ids("bot@example.com", "cmd", ids, HashSet::new());
        assert_eq!(
            r.route_with_sender_id(1238818, "user1238818@ai-goofish.zulipchat.com", "cmd", "help"),
            RoutedMessage::Control(ControlCommand::Help)
        );
        assert_eq!(
            r.route_with_sender_id(9999999, "other@ai-goofish.zulipchat.com", "cmd", "help"),
            RoutedMessage::Ignored
        );
    }

    #[test]
    fn recent_list_keeps_the_optional_directory_intact() {
        assert_eq!(
            parse_control_command("@**drift-bot** list --recent"),
            ControlCommand::ListRecent { dir: None }
        );
        for input in ["list --recent   ~/My Projects", "list ~/My Projects --recent"] {
            assert_eq!(
                parse_control_command(input),
                ControlCommand::ListRecent { dir: Some("~/My Projects".into()) }
            );
        }
        for dir in ["--recently", "my--recent", "/tmp/--recent"] {
            assert_eq!(
                parse_control_command(&format!("list {dir}")),
                ControlCommand::List { dir: Some(dir.into()) }
            );
        }
    }

    #[test]
    fn parses_optimized_control_commands() {
        let r = router();
        assert_eq!(
            r.route("rick@example.com", "control", "list"),
            RoutedMessage::Control(ControlCommand::List { dir: None })
        );
        assert_eq!(
            r.route("rick@example.com", "control", "list ~/src/oss/drift"),
            RoutedMessage::Control(ControlCommand::List {
                dir: Some("~/src/oss/drift".to_string())
            })
        );
        assert_eq!(
            r.route("rick@example.com", "control", "sessions"),
            RoutedMessage::Control(ControlCommand::Sessions)
        );
        assert_eq!(
            r.route("rick@example.com", "control", "open sess-abc-123-full"),
            RoutedMessage::Control(ControlCommand::Open {
                session_id: "sess-abc-123-full".to_string()
            })
        );
        assert_eq!(
            r.route("rick@example.com", "control", "new ~/src/my-project"),
            RoutedMessage::Control(ControlCommand::New {
                cwd: "~/src/my-project".to_string(),
                provider: None,
            })
        );
        assert_eq!(
            r.route("rick@example.com", "control", "close sess-abc-123-full"),
            RoutedMessage::Control(ControlCommand::Close {
                session_id: "sess-abc-123-full".to_string()
            })
        );
    }

    #[test]
    fn parses_legacy_pipe_and_unpipe_aliases() {
        let r = router();
        assert_eq!(
            r.route("rick@example.com", "control", "@**drift-bot** pipe sess-abc-123-full"),
            RoutedMessage::Control(ControlCommand::Pipe {
                session_id: "sess-abc-123-full".to_string()
            })
        );
        assert_eq!(
            r.route("rick@example.com", "control", "unpipe sess-abc-123-full"),
            RoutedMessage::Control(ControlCommand::Unpipe {
                session_id: "sess-abc-123-full".to_string()
            })
        );
    }

    #[test]
    fn routes_full_session_id_topic_to_session_input() {
        let r = router();
        assert_eq!(
            r.route("rick@example.com", "019a2b3c-4d5e-6f70-8192-a3b4c5d6e7f8", "continue"),
            RoutedMessage::SessionInput {
                session_id: "019a2b3c-4d5e-6f70-8192-a3b4c5d6e7f8".to_string(),
                content: "continue".to_string(),
            }
        );
    }
}
