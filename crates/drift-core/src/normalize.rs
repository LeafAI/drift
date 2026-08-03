//! Load-time normalization of persisted message histories.
//!
//! Strict chat APIs require the canonical tool-calling shape: one assistant
//! message carrying *all* of a step's tool calls, immediately followed by one
//! tool-result message per call. Histories written by older drift versions
//! (or corrupted by since-fixed concurrency races) can violate this in ways
//! an Anthropic-shaped endpoint tolerates but an OpenAI-shaped endpoint
//! (OpenAI, DeepSeek) rejects with HTTP 400 — permanently wedging the session
//! when the user switches providers. [`normalize_history`] repairs such
//! histories once, at load time:
//!
//! 1. **Merge**: runs of consecutive assistant tool-call messages (one call
//!    each, no results between) collapse into a single multi-call message.
//! 2. **Relocate**: tool results separated from their call group (e.g. by a
//!    concurrently wedged user message) move to directly follow it; the
//!    wedged message keeps its position otherwise.
//! 3. **Synthesize**: a call with no result anywhere in the history gets a
//!    synthetic "(tool result missing)" result so the pair stays intact.
//! 4. **Drop orphans**: a tool result whose call does not exist anywhere is
//!    removed (strict APIs reject unmatched results).
//!
//! Already-canonical histories pass through untouched (`changed() == false`).

use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::messages::Message;
use aisdk::core::tools::{ToolDetails, ToolResultInfo};

/// What [`normalize_history`] changed, for logging/diagnostics.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct NormalizeReport {
    /// Runs of consecutive single-call assistant messages merged.
    pub merged_call_groups: usize,
    /// Tool results moved to directly follow their call group.
    pub relocated_results: usize,
    /// Synthetic results injected for calls with no result anywhere.
    pub synthesized_results: usize,
    /// Orphan tool results (no matching call) dropped.
    pub dropped_orphan_results: usize,
}

impl NormalizeReport {
    /// True when any repair was applied.
    pub fn changed(&self) -> bool {
        self.merged_call_groups > 0
            || self.relocated_results > 0
            || self.synthesized_results > 0
            || self.dropped_orphan_results > 0
    }
}

/// Tool-call ids carried by an assistant message (empty for non-call
/// messages). `ReasonedResponse` with an empty `tool_calls` is *not* a call
/// message.
fn assistant_call_ids(msg: &Message) -> Vec<String> {
    match msg {
        Message::Assistant(a) => match &a.content {
            LanguageModelResponseContentType::ToolCall(info) => vec![info.tool.id.clone()],
            LanguageModelResponseContentType::ReasonedResponse { tool_calls, .. } => {
                tool_calls.iter().map(|c| c.tool.id.clone()).collect()
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

fn tool_result_id(msg: &Message) -> Option<&str> {
    match msg {
        Message::Tool(t) => Some(t.tool.id.as_str()),
        _ => None,
    }
}

/// Merges the assistant tool-call messages at `indices` (a consecutive run)
/// into one message. A single-message run is returned as-is. Reasoning and
/// text parts are concatenated newline-separated (empty parts skipped); tool
/// calls are concatenated in order.
fn merge_call_run(messages: &[Message], indices: &[usize]) -> Message {
    if indices.len() == 1 {
        return messages[indices[0]].clone();
    }
    let mut reasoning_parts: Vec<String> = Vec::new();
    let mut text_parts: Vec<String> = Vec::new();
    let mut calls = Vec::new();
    for &i in indices {
        if let Message::Assistant(a) = &messages[i] {
            match &a.content {
                LanguageModelResponseContentType::ToolCall(info) => calls.push(info.clone()),
                LanguageModelResponseContentType::ReasonedResponse {
                    reasoning,
                    text,
                    tool_calls,
                    ..
                } => {
                    if !reasoning.is_empty() {
                        reasoning_parts.push(reasoning.clone());
                    }
                    if !text.is_empty() {
                        text_parts.push(text.clone());
                    }
                    calls.extend(tool_calls.iter().cloned());
                }
                _ => {}
            }
        }
    }
    Message::Assistant(aisdk::core::messages::AssistantMessage {
        content: LanguageModelResponseContentType::ReasonedResponse {
            reasoning: reasoning_parts.join("\n"),
            text: text_parts.join("\n"),
            tool_calls: calls,
            extensions: Default::default(),
        },
        usage: None,
    })
}

/// Builds the synthetic result paired with a call whose real result is
/// missing from the history (interrupted turn, legacy corruption).
fn synthetic_result(msg: &Message, call_id: &str) -> Message {
    let name = match msg {
        Message::Assistant(a) => match &a.content {
            LanguageModelResponseContentType::ToolCall(info) => info.tool.name.clone(),
            LanguageModelResponseContentType::ReasonedResponse { tool_calls, .. } => tool_calls
                .iter()
                .find(|c| c.tool.id == call_id)
                .map(|c| c.tool.name.clone())
                .unwrap_or_default(),
            _ => String::new(),
        },
        _ => String::new(),
    };
    Message::Tool(ToolResultInfo {
        tool: ToolDetails { name, id: call_id.to_string() },
        output: Ok(serde_json::Value::String(
            "(tool result missing from session history — the call was interrupted)".to_string(),
        )),
    })
}

/// Normalizes `messages` (with lockstep `compactable` flags and `times`) into
/// the canonical tool-calling shape. See the module docs for the four repairs
/// applied. All three slices are rebuilt together so they stay lockstep.
pub fn normalize_history(
    messages: &mut Vec<Message>,
    compactable: &mut Vec<bool>,
    times: &mut Vec<chrono::DateTime<chrono::Utc>>,
) -> NormalizeReport {
    use std::collections::HashSet;

    let n = messages.len();
    let mut report = NormalizeReport::default();

    // Every call id anywhere in the history (orphan detection).
    let all_call_ids: HashSet<String> =
        messages.iter().flat_map(assistant_call_ids).collect();

    let now = chrono::Utc::now();
    let flag_at = |i: usize, flags: &[bool]| flags.get(i).copied().unwrap_or(true);
    let time_at = |i: usize, ts: &[chrono::DateTime<chrono::Utc>]| {
        ts.get(i).copied().unwrap_or(now)
    };

    let mut out_msgs: Vec<Message> = Vec::with_capacity(n);
    let mut out_flags: Vec<bool> = Vec::with_capacity(n);
    let mut out_times: Vec<chrono::DateTime<chrono::Utc>> = Vec::with_capacity(n);
    let mut consumed = vec![false; n];

    let mut i = 0;
    while i < n {
        if consumed[i] {
            i += 1;
            continue;
        }

        // Unconsumed tool result: either an orphan (dropped) or one that a
        // call group will claim (skipped here, emitted next to its group).
        if let Some(id) = tool_result_id(&messages[i]) {
            if !all_call_ids.contains(id) {
                report.dropped_orphan_results += 1;
                consumed[i] = true;
            }
            // Non-orphan: leave unconsumed; its group claims it (whether the
            // group appears before or after this index).
            i += 1;
            continue;
        }

        let ids = assistant_call_ids(&messages[i]);
        if ids.is_empty() {
            out_msgs.push(messages[i].clone());
            out_flags.push(flag_at(i, compactable));
            out_times.push(time_at(i, times));
            consumed[i] = true;
            i += 1;
            continue;
        }

        // Start of a call group: absorb the consecutive run of assistant
        // tool-call messages (no other message kinds between).
        let mut run = vec![i];
        let mut j = i + 1;
        while j < n && !assistant_call_ids(&messages[j]).is_empty() {
            run.push(j);
            j += 1;
        }
        let group_ids: Vec<String> =
            run.iter().flat_map(|&k| assistant_call_ids(&messages[k])).collect();

        if run.len() > 1 {
            report.merged_call_groups += 1;
        }
        let group_msg = merge_call_run(messages, &run);
        out_msgs.push(group_msg.clone());
        out_flags.push(flag_at(i, compactable));
        out_times.push(time_at(i, times));
        for &k in &run {
            consumed[k] = true;
        }

        // Claim each call's result: the first unconsumed matching result
        // anywhere in the history. A result not found directly in the run of
        // results following the group counts as relocated.
        let results_end = {
            // Indices of the contiguous tool-result run right after the group.
            let mut e = j;
            while e < n && tool_result_id(&messages[e]).is_some() {
                e += 1;
            }
            e
        };
        for id in &group_ids {
            let found = (0..n).find(|&k| {
                !consumed[k] && tool_result_id(&messages[k]).is_some_and(|rid| rid == *id)
            });
            match found {
                Some(k) => {
                    if k < j || k >= results_end {
                        report.relocated_results += 1;
                    }
                    out_msgs.push(messages[k].clone());
                    out_flags.push(flag_at(k, compactable));
                    out_times.push(time_at(k, times));
                    consumed[k] = true;
                }
                None => {
                    report.synthesized_results += 1;
                    out_msgs.push(synthetic_result(&group_msg, id));
                    out_flags.push(true);
                    out_times.push(time_at(i, times));
                }
            }
        }

        i = j;
    }

    *messages = out_msgs;
    *compactable = out_flags;
    *times = out_times;
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use aisdk::core::messages::{AssistantMessage, UserMessage};
    use aisdk::core::tools::ToolCallInfo;

    fn call(id: &str, name: &str) -> Message {
        let mut info = ToolCallInfo::new(name);
        info.id(id.to_string());
        info.input(serde_json::json!({}));
        Message::Assistant(AssistantMessage {
            content: LanguageModelResponseContentType::ToolCall(info),
            usage: None,
        })
    }

    fn result(id: &str, name: &str) -> Message {
        Message::Tool(ToolResultInfo {
            tool: ToolDetails { name: name.to_string(), id: id.to_string() },
            output: Ok(serde_json::Value::String("ok".to_string())),
        })
    }

    fn user(text: &str) -> Message {
        Message::User(UserMessage::new(text))
    }

    fn run(mut msgs: Vec<Message>) -> (Vec<Message>, NormalizeReport) {
        let mut flags = vec![true; msgs.len()];
        let mut times = vec![chrono::Utc::now(); msgs.len()];
        let report = normalize_history(&mut msgs, &mut flags, &mut times);
        assert_eq!(msgs.len(), flags.len());
        assert_eq!(msgs.len(), times.len());
        (msgs, report)
    }

    #[test]
    fn canonical_history_is_untouched() {
        let msgs = vec![
            user("go"),
            call("a", "file_read"),
            result("a", "file_read"),
            user("next"),
        ];
        let (out, report) = run(msgs.clone());
        assert!(!report.changed(), "report: {report:?}");
        assert_eq!(out.len(), 4);
    }

    #[test]
    fn consecutive_single_call_assistants_merge() {
        // The kimi-recorded parallel-call shape that DeepSeek rejects.
        let (out, report) = run(vec![
            user("go"),
            call("a", "file_read"),
            call("b", "directory_list"),
            result("a", "file_read"),
            result("b", "directory_list"),
        ]);
        assert_eq!(report.merged_call_groups, 1);
        assert_eq!(out.len(), 4); // user, merged call, result a, result b
        let ids = assistant_call_ids(&out[1]);
        assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
        assert_eq!(tool_result_id(&out[2]), Some("a"));
        assert_eq!(tool_result_id(&out[3]), Some("b"));
    }

    #[test]
    fn wedged_user_message_moves_after_results() {
        // The corruption shape from the fixed message-ordering race: a user
        // message inserted between the call and its result.
        let (out, report) = run(vec![
            call("a", "shell_exec"),
            user("wedged mid-group"),
            result("a", "shell_exec"),
        ]);
        assert_eq!(report.relocated_results, 1);
        assert_eq!(out.len(), 3);
        assert!(!assistant_call_ids(&out[0]).is_empty());
        assert_eq!(tool_result_id(&out[1]), Some("a"));
        assert!(matches!(&out[2], Message::User(u) if u.content == "wedged mid-group"));
    }

    #[test]
    fn interrupted_call_gets_synthetic_result() {
        let (out, report) = run(vec![call("a", "web_fetch"), user("what happened?")]);
        assert_eq!(report.synthesized_results, 1);
        assert_eq!(out.len(), 3);
        match &out[1] {
            Message::Tool(t) => {
                assert_eq!(t.tool.id, "a");
                assert_eq!(t.tool.name, "web_fetch");
                assert!(
                    matches!(&t.output, Ok(serde_json::Value::String(s)) if s.contains("missing"))
                );
            }
            other => panic!("expected synthetic tool result, got {other:?}"),
        }
    }

    #[test]
    fn orphan_result_is_dropped() {
        let (out, report) = run(vec![user("hi"), result("ghost", "file_read"), user("bye")]);
        assert_eq!(report.dropped_orphan_results, 1);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn reasoned_response_calls_participate_in_pairing() {
        let mut info_a = ToolCallInfo::new("x");
        info_a.id("a".to_string());
        info_a.input(serde_json::json!({}));
        let reasoned = Message::Assistant(AssistantMessage {
            content: LanguageModelResponseContentType::ReasonedResponse {
                reasoning: "thinking".to_string(),
                text: String::new(),
                tool_calls: vec![info_a],
                extensions: Default::default(),
            },
            usage: None,
        });
        let (out, report) = run(vec![reasoned, result("a", "x"), user("k")]);
        assert!(!report.changed(), "canonical reasoned group must pass through: {report:?}");
        assert_eq!(out.len(), 3);
    }

    #[test]
    fn merge_preserves_reasoning_and_text() {
        let mut info_a = ToolCallInfo::new("x");
        info_a.id("a".to_string());
        info_a.input(serde_json::json!({}));
        let reasoned = Message::Assistant(AssistantMessage {
            content: LanguageModelResponseContentType::ReasonedResponse {
                reasoning: "why".to_string(),
                text: "doing it".to_string(),
                tool_calls: vec![info_a],
                extensions: Default::default(),
            },
            usage: None,
        });
        let (out, report) =
            run(vec![reasoned, call("b", "y"), result("a", "x"), result("b", "y")]);
        assert_eq!(report.merged_call_groups, 1);
        match &out[0] {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::ReasonedResponse {
                    reasoning,
                    text,
                    tool_calls,
                    ..
                } => {
                    assert_eq!(reasoning, "why");
                    assert_eq!(text, "doing it");
                    assert_eq!(tool_calls.len(), 2);
                }
                other => panic!("expected ReasonedResponse, got {other:?}"),
            },
            other => panic!("expected assistant, got {other:?}"),
        }
    }

    #[test]
    fn result_arriving_before_its_call_is_claimed_by_the_group() {
        // Degenerate ordering: result persisted ahead of its call. The group
        // still claims it (relocation), and it isn't dropped as an orphan.
        let (out, report) = run(vec![result("a", "x"), call("a", "x"), user("k")]);
        assert_eq!(report.dropped_orphan_results, 0);
        assert_eq!(report.relocated_results, 1);
        assert_eq!(out.len(), 3);
        assert!(!assistant_call_ids(&out[0]).is_empty());
        assert_eq!(tool_result_id(&out[1]), Some("a"));
    }
}
