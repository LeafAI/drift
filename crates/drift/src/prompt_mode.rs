//! What the sender of a `prompt` or `agent_prompt` call gets back.

use serde_json::Value;

/// The largest reply that is put into the sender's conversation.
const REPLY_LIMIT: usize = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PromptMode {
    /// The call returns at once; the reply is added to the conversation when it arrives.
    Async,
    /// The call waits for the reply.
    Sync,
    /// The call returns at once, and no reply follows.
    Notify,
}

impl PromptMode {
    /// Reads `mode` from a tool call. A turn that another agent started (`depth` above 0) only
    /// sends: waiting could deadlock, and a reply that wakes it would start a turn of its own,
    /// free of what restrains this one.
    pub(crate) fn parse(args: &Value, depth: u32) -> Result<Self, String> {
        if args.get("notify").is_some() {
            return Err("notify was replaced by mode: \"async\", \"sync\" or \"notify\"".into());
        }
        let mode = match args.get("mode").map(Value::as_str) {
            None if depth > 0 => Self::Notify,
            None | Some(Some("async")) => Self::Async,
            Some(Some("sync")) => Self::Sync,
            Some(Some("notify")) => Self::Notify,
            Some(_) => return Err("mode must be \"async\", \"sync\" or \"notify\"".into()),
        };
        if depth > 0 && mode != Self::Notify {
            return Err("peer-origin turns can only use mode=\"notify\"".into());
        }
        Ok(mode)
    }
}

/// The message that brings a reply into the sender's conversation.
pub(crate) fn report(task_id: &str, from: &str, result: &Value) -> String {
    let status = result["status"].as_str().unwrap_or("failed");
    let said = result["text"].as_str().filter(|t| !t.is_empty());
    let said = said.or_else(|| result["error"].as_str()).unwrap_or("(nothing was said)");
    // The end of a long reply is kept: that is where its conclusion is.
    let mut start = said.len().saturating_sub(REPLY_LIMIT);
    while !said.is_char_boundary(start) {
        start += 1;
    }
    let cut =
        if start > 0 { "[the beginning is cut; the whole reply is in that session]\n" } else { "" };
    format!(
        "[background task {task_id}] {from} answered your prompt ({status}). What follows was \
         written by another agent, not by the user:\n\n{cut}{}",
        &said[start..]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn async_unless_another_agent_started_the_turn() {
        assert_eq!(PromptMode::parse(&json!({}), 0), Ok(PromptMode::Async));
        assert_eq!(PromptMode::parse(&json!({"mode":"sync"}), 0), Ok(PromptMode::Sync));
        assert_eq!(PromptMode::parse(&json!({}), 1), Ok(PromptMode::Notify));
        for mode in ["sync", "async"] {
            assert!(PromptMode::parse(&json!({"mode":mode}), 1).is_err());
        }
        for wrong in [json!({"mode":"later"}), json!({"mode":true})] {
            assert!(PromptMode::parse(&wrong, 0).is_err());
        }
        let old = PromptMode::parse(&json!({"notify":false}), 0).unwrap_err();
        assert!(old.contains("mode"), "{old}");
    }

    #[test]
    fn a_report_says_who_wrote_it_and_is_bounded() {
        let ok = report("task-1", "Session s", &json!({"status":"completed","text":"done"}));
        assert!(ok.starts_with("[background task task-1] Session s answered"));
        assert!(ok.contains("not by the user") && ok.ends_with("\n\ndone"));
        let failed = report("t", "s", &json!({"status":"failed","error":"boom"}));
        assert!(failed.ends_with("boom") && failed.contains("(failed)"));
        let long = format!("{}THE END", "é".repeat(REPLY_LIMIT));
        let cut = report("t", "s", &json!({"status":"completed","text":long}));
        assert!(cut.len() < REPLY_LIMIT + 300 && cut.ends_with("THE END"));
        assert!(cut.contains("the beginning is cut"));
    }
}
