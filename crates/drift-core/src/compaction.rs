//! Pure, LLM-free planning for reactive context compaction.
//!
//! [`plan_compaction`] splits a message history into the parts kept verbatim
//! (`head` = leading system/developer messages, `tail` = the most recent
//! messages) and the older middle to be summarized (`summarize`). Tool-call /
//! tool-result groups are never split across the summarize/tail boundary, and
//! a prior summary message (recognized by [`COMPACTION_MARKER`]) is folded back
//! into `summarize` so re-compaction keeps exactly one summary in history.

use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::messages::Message;

/// Stable, machine-recognizable prefix carried by an inserted summary message.
pub const COMPACTION_MARKER: &str = "[drift:compaction-summary v1]";

/// The result of planning a compaction: the three contiguous partitions of the
/// original message list. `head ++ summarize ++ tail` is a permutation-free
/// concatenation of the input (order preserved).
#[derive(Debug, Clone, Default)]
pub struct CompactionPlan {
    /// Leading system/developer messages, kept verbatim at the front.
    pub head: Vec<Message>,
    /// Older messages to be folded into a single LLM-generated summary.
    pub summarize: Vec<Message>,
    /// Middle-region messages flagged uncompactable, kept verbatim (in order)
    /// between the summary and the tail.
    pub keep_from_middle: Vec<Message>,
    /// The most recent messages, kept verbatim at the end.
    pub tail: Vec<Message>,
}

/// True when an assistant message contains one or more tool calls (and thus
/// must stay grouped with the `Tool` result messages that follow it).
fn assistant_has_tool_calls(msg: &Message) -> bool {
    match msg {
        Message::Assistant(a) => match &a.content {
            LanguageModelResponseContentType::ToolCall(_) => true,
            LanguageModelResponseContentType::ReasonedResponse { tool_calls, .. } => {
                !tool_calls.is_empty()
            }
            _ => false,
        },
        _ => false,
    }
}

/// Plans a compaction over `messages`, keeping `keep_recent` trailing messages
/// verbatim. Returns a plan whose `summarize` is empty when there is nothing
/// worth compacting (history too short, or only head + one recent group).
///
/// Middle-region messages whose `compactable[i] == false` are pulled out of
/// `summarize` into `keep_from_middle` (order preserved) so they survive
/// compaction verbatim. `compactable` is indexed in lockstep with `messages`;
/// missing entries (a shorter slice) default to compactable.
pub fn plan_compaction(
    messages: &[Message],
    keep_recent: usize,
    compactable: &[bool],
) -> CompactionPlan {
    let n = messages.len();

    // 1. Head: leading System/Developer messages.
    let mut head_end = 0;
    while head_end < n && matches!(messages[head_end], Message::System(_) | Message::Developer(_)) {
        head_end += 1;
    }

    // 2. Tail: the last `keep_recent` messages, but move the boundary earlier so
    //    it never begins inside a tool group (Assistant tool-call + Tool result).
    let mut tail_start = n.saturating_sub(keep_recent).max(head_end);
    // If the message just before tail_start is an assistant tool-call (or the
    // tail starts on a Tool result), walk back to the group leader.
    while tail_start > head_end {
        let starts_on_tool_result = matches!(messages[tail_start], Message::Tool(_));
        let prev_is_tool_call = assistant_has_tool_calls(&messages[tail_start - 1]);
        if starts_on_tool_result || prev_is_tool_call {
            tail_start -= 1;
        } else {
            break;
        }
    }

    // 3. Middle region: everything between head and tail. Messages flagged
    //    uncompactable are pulled into `keep_from_middle` (verbatim); the rest
    //    go to `summarize`. Any prior marker summary that sits here is naturally
    //    re-summarized, keeping exactly one marker in history.
    let head = messages[..head_end].to_vec();
    let mut summarize = Vec::new();
    let mut keep_from_middle = Vec::new();
    for (i, message) in messages.iter().enumerate().take(tail_start).skip(head_end) {
        if compactable.get(i).copied().unwrap_or(true) {
            summarize.push(message.clone());
        } else {
            keep_from_middle.push(message.clone());
        }
    }
    let tail = messages[tail_start..].to_vec();

    CompactionPlan { head, summarize, keep_from_middle, tail }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aisdk::core::language_model::LanguageModelResponseContentType;
    use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
    use aisdk::core::tools::{ToolCallInfo, ToolResultInfo};

    fn sys(s: &str) -> Message {
        Message::System(SystemMessage::new(s))
    }
    fn user(s: &str) -> Message {
        Message::User(UserMessage::new(s))
    }
    fn asst(s: &str) -> Message {
        Message::Assistant(AssistantMessage::from(s.to_string()))
    }
    fn asst_toolcall(name: &str) -> Message {
        Message::Assistant(AssistantMessage::new(
            LanguageModelResponseContentType::ToolCall(ToolCallInfo::new(name)),
            None,
        ))
    }
    fn tool_result(name: &str) -> Message {
        Message::Tool(ToolResultInfo::new(name))
    }

    #[test]
    fn short_history_yields_empty_summarize() {
        let msgs = vec![sys("s"), user("hi"), asst("hello")];
        let plan = plan_compaction(&msgs, 8, &[]);
        assert!(plan.summarize.is_empty());
    }

    #[test]
    fn system_kept_in_head_recent_in_tail() {
        let msgs =
            vec![sys("s"), user("u1"), asst("a1"), user("u2"), asst("a2"), user("u3"), asst("a3")];
        let plan = plan_compaction(&msgs, 2, &[]);
        assert!(matches!(plan.head.first(), Some(Message::System(_))));
        assert_eq!(plan.tail.len(), 2);
        assert!(!plan.summarize.is_empty());
        // total preserved
        assert_eq!(plan.head.len() + plan.summarize.len() + plan.tail.len(), msgs.len());
    }

    #[test]
    fn tool_pair_not_split_across_summarize_tail_boundary() {
        // boundary at keep_recent=1 would otherwise put the Tool result in tail
        // and leave the Assistant tool-call in summarize.
        let msgs = vec![sys("s"), user("u1"), asst_toolcall("read_file"), tool_result("read_file")];
        let plan = plan_compaction(&msgs, 1, &[]);
        // tail must not begin with a Tool message orphaned from its call
        if let Some(Message::Tool(_)) = plan.tail.first() {
            panic!("tail starts with orphaned tool result");
        }
    }

    #[test]
    fn existing_marker_is_folded_into_summarize() {
        let msgs = vec![
            sys("s"),
            user(&format!("{COMPACTION_MARKER} earlier summary text")),
            asst("Understood."),
            user("u1"),
            asst("a1"),
            user("u2"),
            asst("a2"),
        ];
        let plan = plan_compaction(&msgs, 2, &[]);
        // The marker message must not remain in head/tail; it is folded for re-summarization.
        let in_head = plan
            .head
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER)));
        let in_tail = plan
            .tail
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER)));
        assert!(!in_head && !in_tail);
        assert!(
            plan.summarize
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER)))
        );
    }

    #[test]
    fn smaller_keep_recent_summarizes_more() {
        let msgs =
            vec![sys("s"), user("u1"), asst("a1"), user("u2"), asst("a2"), user("u3"), asst("a3")];
        let big = plan_compaction(&msgs, 4, &[]);
        let small = plan_compaction(&msgs, 2, &[]);
        assert!(small.summarize.len() >= big.summarize.len());
    }

    #[test]
    fn uncompactable_middle_message_is_kept_not_summarized() {
        // head=sys, middle=u1,a1,u2,a2 (mark a1 uncompactable), tail=u3,a3
        let msgs =
            vec![sys("s"), user("u1"), asst("a1"), user("u2"), asst("a2"), user("u3"), asst("a3")];
        let mut flags = vec![true; msgs.len()];
        flags[2] = false; // a1 protected
        let plan = plan_compaction(&msgs, 2, &flags);
        assert!(plan.summarize.iter().all(|m| !matches!(m, Message::Assistant(a) if matches!(&a.content, LanguageModelResponseContentType::Text(t) if t=="a1"))));
        assert!(plan.keep_from_middle.iter().any(|m| matches!(m, Message::Assistant(a) if matches!(&a.content, LanguageModelResponseContentType::Text(t) if t=="a1"))));
    }

    #[test]
    fn all_compactable_matches_previous_behavior() {
        let msgs =
            vec![sys("s"), user("u1"), asst("a1"), user("u2"), asst("a2"), user("u3"), asst("a3")];
        let flags = vec![true; msgs.len()];
        let plan = plan_compaction(&msgs, 2, &flags);
        assert!(plan.keep_from_middle.is_empty());
        assert_eq!(plan.tail.len(), 2);
        assert!(!plan.summarize.is_empty());
    }
}
