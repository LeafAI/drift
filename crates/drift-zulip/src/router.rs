use std::collections::HashSet;

/// Control commands accepted in the configured Zulip control topic.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlCommand {
    List,
    Pipe { session_id: String },
    Unpipe { session_id: String },
    Piped,
    Cancel { session_id: String },
    Help,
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

pub fn parse_control_command(input: &str) -> ControlCommand {
    let cleaned = strip_leading_mention(input.trim());
    let mut parts = cleaned.split_whitespace();
    let Some(cmd) = parts.next() else {
        return ControlCommand::Help;
    };
    let arg = parts.next().map(str::to_string);

    match cmd.to_ascii_lowercase().as_str() {
        "list" | "sessions" => ControlCommand::List,
        "piped" => ControlCommand::Piped,
        "help" => ControlCommand::Help,
        "pipe" => match arg {
            Some(session_id) => ControlCommand::Pipe { session_id },
            None => ControlCommand::Unknown("usage: pipe <session_id>".to_string()),
        },
        "unpipe" | "close" => match arg {
            Some(session_id) => ControlCommand::Unpipe { session_id },
            None => ControlCommand::Unknown("usage: unpipe <session_id>".to_string()),
        },
        "cancel" => match arg {
            Some(session_id) => ControlCommand::Cancel { session_id },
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
    fn parses_control_commands_with_and_without_mention() {
        let r = router();
        assert_eq!(
            r.route("rick@example.com", "control", "list"),
            RoutedMessage::Control(ControlCommand::List)
        );
        assert_eq!(
            r.route("rick@example.com", "control", "@**drift-bot** pipe sess-abc-123-full"),
            RoutedMessage::Control(ControlCommand::Pipe {
                session_id: "sess-abc-123-full".to_string()
            })
        );
        assert_eq!(
            r.route("rick@example.com", "control", "close sess-abc-123-full"),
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
