//! Paging through a session's message history.
//!
//! A client that opens a session usually wants its last few messages, and the
//! rest only if the user scrolls back. Everything here is pure: it works on
//! the message list a session already holds and decides which part to hand
//! out, and how a client names the place it has reached.
//!
//! A place is named by a [`HistoryCursor`]: the timestamp and a content digest
//! of one message, plus the index it had. Neither half is enough alone. Every
//! message appended in one batch gets the same timestamp, and compaction
//! restamps the whole history, so a timestamp does not identify a message; the
//! index does until the history is rewritten (compaction, load-time repair),
//! and then the digest finds the message again wherever it went.

use aisdk::core::messages::Message;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::persistence::StoredMessage;

/// How many hex characters of the SHA-256 a cursor carries. The digest tells
/// messages of one session apart; it is not a security boundary.
const DIGEST_HEX_LEN: usize = 32;

/// Names one message of a session: the oldest one a client already has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCursor {
    /// Where the message was when the cursor was made. A hint: it is checked
    /// against `ts` and `digest`, and ignored when they do not match.
    #[serde(default)]
    pub index: usize,
    pub ts: DateTime<Utc>,
    pub digest: String,
}

/// The part of a history chosen for one page: `messages[start..end]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryWindow {
    pub start: usize,
    pub end: usize,
    /// Whether anything a client would be shown lies before `start`.
    pub has_more: bool,
    /// Names `messages[start]`, to ask for the page before this one. `None`
    /// for an empty window.
    pub cursor: Option<HistoryCursor>,
}

/// Which part of a session's history a page is taken from.
#[derive(Debug, Clone, Copy)]
pub enum HistoryRange<'a> {
    /// The newest messages.
    Newest,
    /// The messages just before the one the cursor names.
    Before(&'a HistoryCursor),
    /// The newest messages, reaching back at least to the one the cursor
    /// names. If that message is gone, the same as [`HistoryRange::Newest`].
    NewestSince(&'a HistoryCursor),
    /// Everything after the message the cursor names: what a client that was
    /// cut off there has missed.
    After(&'a HistoryCursor),
}

/// One page of a session's history, with the messages themselves.
#[derive(Debug, Clone)]
pub struct HistoryPage {
    /// `window.start..window.end` of the session's history, oldest first.
    pub messages: Vec<Message>,
    /// When each of `messages` was recorded, in the same order.
    pub times: Vec<DateTime<Utc>>,
    pub window: HistoryWindow,
    /// Names the newest message the session held when the page was taken: a
    /// client that has the page can later ask for what came after it.
    pub end: Option<HistoryCursor>,
    /// How many messages the session held when the page was taken.
    pub total: usize,
}

/// A stable digest of one message's content.
///
/// Taken over the same form the message is saved in, so it is the same before
/// and after a restart.
pub fn message_digest(message: &Message) -> String {
    let bytes = serde_json::to_vec(&StoredMessage::from(message)).unwrap_or_default();
    let mut hex = String::with_capacity(DIGEST_HEX_LEN);
    for byte in Sha256::digest(&bytes).iter().take(DIGEST_HEX_LEN / 2) {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// The cursor naming `messages[index]`, if there is such a message.
pub fn cursor_at(
    messages: &[Message],
    times: &[DateTime<Utc>],
    index: usize,
) -> Option<HistoryCursor> {
    let message = messages.get(index)?;
    Some(HistoryCursor {
        index,
        ts: times.get(index).copied().unwrap_or_default(),
        digest: message_digest(message),
    })
}

/// Finds the message `cursor` names, or `None` if it is no longer in the
/// history (compaction folded it into a summary).
///
/// Tries the cheapest match first: the hinted index, then any message with the
/// same timestamp, then the digest alone. The last pass digests every message,
/// and is only reached after the history was rewritten. Two messages with the
/// same content are told apart by the first two passes only; after a rewrite
/// the newest of them is taken.
pub fn locate(
    messages: &[Message],
    times: &[DateTime<Utc>],
    cursor: &HistoryCursor,
) -> Option<usize> {
    let same_time = |i: usize| times.get(i) == Some(&cursor.ts);
    let same_content = |i: usize| message_digest(&messages[i]) == cursor.digest;

    if cursor.index < messages.len() && same_time(cursor.index) && same_content(cursor.index) {
        return Some(cursor.index);
    }
    let indices = || (0..messages.len()).rev();
    indices()
        .find(|&i| same_time(i) && same_content(i))
        .or_else(|| indices().find(|&i| !same_time(i) && same_content(i)))
}

/// Whether a client is shown `message` at all. The system prompt is not.
fn is_shown(message: &Message) -> bool {
    !matches!(message, Message::System(_) | Message::Developer(_))
}

/// Chooses the last `limit` messages before `end` (all of them for a `limit`
/// of `usize::MAX`).
///
/// The window never starts inside a tool exchange: it is widened backwards to
/// the first message that made the calls, so a page always holds a call
/// together with its results. A page can therefore be longer than `limit`.
pub fn window(
    messages: &[Message],
    times: &[DateTime<Utc>],
    end: usize,
    limit: usize,
) -> HistoryWindow {
    let end = end.min(messages.len());
    window_from(messages, times, end.saturating_sub(limit), end)
}

/// Chooses the last `limit` messages, and more if that is what it takes to
/// reach back to `messages[reach]`.
///
/// For a client loading a session again (after a reconnect, or once a turn it
/// only saw part of has ended): it names the oldest message it was showing,
/// and gets back everything from there on, however much was added since.
pub fn window_reaching(
    messages: &[Message],
    times: &[DateTime<Utc>],
    limit: usize,
    reach: usize,
) -> HistoryWindow {
    let end = messages.len();
    window_from(messages, times, end.saturating_sub(limit).min(reach), end)
}

/// Whether `message` is an assistant turn that calls tools.
fn makes_calls(message: &Message) -> bool {
    use aisdk::core::language_model::LanguageModelResponseContentType as Content;
    match message {
        Message::Assistant(assistant) => match &assistant.content {
            Content::ToolCall(_) => true,
            Content::ReasonedResponse { tool_calls, .. } => !tool_calls.is_empty(),
            _ => false,
        },
        _ => false,
    }
}

/// Whether a page starting at `start` would begin inside a tool exchange: on a
/// result, or on a call that belongs with the call before it (histories from
/// older versions hold one message per call of a batch, the results after the
/// last of them).
fn splits_an_exchange(messages: &[Message], start: usize) -> bool {
    matches!(messages[start], Message::Tool(_))
        || (makes_calls(&messages[start]) && makes_calls(&messages[start - 1]))
}

/// Everything after `messages[known]`, or `None` if that is more than `limit`.
/// It starts exactly there, inside a tool exchange if need be: the client has
/// what came before.
pub fn window_after(
    messages: &[Message],
    times: &[DateTime<Utc>],
    known: usize,
    limit: usize,
) -> Option<HistoryWindow> {
    let (start, end) = (known + 1, messages.len());
    (end - start <= limit).then(|| HistoryWindow {
        start,
        end,
        has_more: messages[..start].iter().any(is_shown),
        cursor: cursor_at(messages, times, start),
    })
}

/// The window `start..end`, with `start` moved back out of any tool exchange.
fn window_from(
    messages: &[Message],
    times: &[DateTime<Utc>],
    mut start: usize,
    end: usize,
) -> HistoryWindow {
    while start > 0 && start < end && splits_an_exchange(messages, start) {
        start -= 1;
    }
    HistoryWindow {
        start,
        end,
        has_more: messages[..start].iter().any(is_shown),
        cursor: (start < end).then(|| cursor_at(messages, times, start)).flatten(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aisdk::core::language_model::LanguageModelResponseContentType;
    use aisdk::core::messages::{AssistantMessage, UserMessage};
    use aisdk::core::tools::{ToolCallInfo, ToolDetails, ToolResultInfo};

    fn system() -> Message {
        Message::System("be helpful".into())
    }

    fn user(text: &str) -> Message {
        Message::User(UserMessage::new(text))
    }

    fn call(id: &str) -> Message {
        let mut info = ToolCallInfo::new("shell_exec");
        info.id(id.to_string());
        info.input(serde_json::json!({ "command": id }));
        Message::Assistant(AssistantMessage {
            content: LanguageModelResponseContentType::ToolCall(info),
            usage: None,
        })
    }

    fn result(id: &str) -> Message {
        Message::Tool(ToolResultInfo {
            tool: ToolDetails { name: "shell_exec".to_string(), id: id.to_string() },
            output: Ok(serde_json::Value::String(format!("output of {id}"))),
            ..Default::default()
        })
    }

    /// Timestamps one second apart, so each message has its own.
    fn spaced(count: usize) -> Vec<DateTime<Utc>> {
        let base = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z").unwrap().to_utc();
        (0..count).map(|i| base + chrono::Duration::seconds(i as i64)).collect()
    }

    fn texts(messages: &[Message]) -> Vec<String> {
        messages
            .iter()
            .map(|m| match StoredMessage::from(m) {
                StoredMessage::User { content, .. } => content,
                StoredMessage::Tool { tool_call_id, .. } => format!("result:{tool_call_id}"),
                StoredMessage::ToolCall { tool_call_id, .. } => format!("call:{tool_call_id}"),
                _ => "other".to_string(),
            })
            .collect()
    }

    #[test]
    fn the_last_messages_are_chosen_and_the_rest_is_reported() {
        let messages = vec![system(), user("a"), user("b"), user("c"), user("d")];
        let times = spaced(messages.len());
        let page = window(&messages, &times, messages.len(), 2);
        assert_eq!((page.start, page.end), (3, 5));
        assert!(page.has_more);
        assert_eq!(page.cursor.as_ref().map(|c| c.index), Some(3));
    }

    #[test]
    fn a_window_reaching_the_system_prompt_has_nothing_more() {
        let messages = vec![system(), user("a"), user("b")];
        let times = spaced(messages.len());
        let page = window(&messages, &times, messages.len(), 2);
        assert_eq!(page.start, 1);
        assert!(!page.has_more, "only the system prompt is left, and it is never shown");
        assert!(!window(&messages, &times, messages.len(), 50).has_more);
    }

    #[test]
    fn a_window_never_starts_on_a_tool_result() {
        let messages = vec![user("go"), call("c1"), result("c1"), result("c1b"), user("done")];
        let times = spaced(messages.len());
        // A limit of 2 would start on the second result; the call comes with it.
        let page = window(&messages, &times, messages.len(), 2);
        assert_eq!(page.start, 1);
        assert_eq!(
            texts(&messages[page.start..page.end]),
            ["call:c1", "result:c1", "result:c1b", "done"]
        );
    }

    #[test]
    fn a_window_never_starts_between_the_calls_of_one_batch() {
        // The older shape: one message per call, the results after the last call.
        let messages =
            vec![user("go"), call("a"), call("b"), result("a"), result("b"), user("done")];
        let times = spaced(messages.len());
        // The last message alone is outside the exchange; anything reaching into it takes it whole.
        assert_eq!(window(&messages, &times, messages.len(), 1).start, 5);
        for limit in 2..=5 {
            let page = window(&messages, &times, messages.len(), limit);
            assert_eq!(page.start, 1, "limit {limit} must take the whole exchange");
        }
        // Two exchanges one after the other are still two pages.
        let apart = vec![call("a"), result("a"), call("b"), result("b")];
        assert_eq!(window(&apart, &spaced(4), 4, 2).start, 2);
    }

    #[test]
    fn pages_walked_back_to_the_start_cover_every_message_once() {
        let mut messages = vec![system()];
        for turn in 0..7 {
            messages.push(user(&format!("u{turn}")));
            messages.push(call(&format!("c{turn}")));
            messages.push(result(&format!("c{turn}")));
        }
        let times = spaced(messages.len());

        let mut collected: Vec<String> = Vec::new();
        let mut end = messages.len();
        let mut pages = 0;
        loop {
            let page = window(&messages, &times, end, 4);
            let mut chunk = texts(&messages[page.start..page.end]);
            chunk.append(&mut collected);
            collected = chunk;
            pages += 1;
            if !page.has_more {
                break;
            }
            let cursor = page.cursor.expect("a page with more before it names its start");
            end = locate(&messages, &times, &cursor).expect("the cursor is still there");
            assert_eq!(end, page.start);
        }
        assert!(pages > 2);
        let shown: Vec<String> = texts(&messages).into_iter().filter(|t| t != "other").collect();
        let collected: Vec<String> = collected.into_iter().filter(|t| t != "other").collect();
        assert_eq!(collected, shown);
    }

    #[test]
    fn a_window_reaches_back_to_a_message_the_limit_would_have_left_out() {
        let messages: Vec<Message> = (0..10).map(|i| user(&format!("m{i}"))).collect();
        let times = spaced(messages.len());
        let reached = window_reaching(&messages, &times, 2, 4);
        assert_eq!((reached.start, reached.end), (4, 10));
        assert!(reached.has_more);
        // A message the limit already covers changes nothing.
        assert_eq!(window_reaching(&messages, &times, 2, 9).start, 8);
        // Reaching a tool result brings its call along.
        let tools = vec![user("go"), call("c"), result("c"), user("end")];
        assert_eq!(window_reaching(&tools, &spaced(4), 1, 2).start, 1);
    }

    #[test]
    fn a_window_after_a_message_is_exactly_what_followed_it() {
        let messages = vec![user("go"), call("c"), result("c"), user("end")];
        let times = spaced(4);
        let after = window_after(&messages, &times, 1, 10).unwrap();
        assert_eq!((after.start, after.end), (2, 4), "not widened: the call is already there");
        let nothing = window_after(&messages, &times, 3, 10).unwrap();
        assert_eq!((nothing.start, nothing.end, nothing.cursor), (4, 4, None));
        assert!(window_after(&messages, &times, 0, 2).is_none(), "three messages, two allowed");
    }

    #[test]
    fn an_empty_range_is_an_empty_window() {
        let messages = vec![user("a")];
        let times = spaced(1);
        let page = window(&messages, &times, 0, 10);
        assert_eq!((page.start, page.end), (0, 0));
        assert!(!page.has_more);
        assert!(page.cursor.is_none());
    }

    #[test]
    fn a_cursor_is_found_by_its_hint_when_nothing_moved() {
        let messages = vec![user("a"), user("b"), user("c")];
        let times = spaced(3);
        let cursor = cursor_at(&messages, &times, 1).unwrap();
        assert_eq!(locate(&messages, &times, &cursor), Some(1));
    }

    #[test]
    fn identical_messages_stamped_together_are_told_apart_by_the_hint() {
        // One batch: same content, same timestamp. Only the index differs.
        let messages = vec![user("first"), user("same"), user("same"), user("last")];
        let stamp = spaced(1)[0];
        let times = vec![stamp; 4];
        let cursor = cursor_at(&messages, &times, 1).unwrap();
        assert_eq!(locate(&messages, &times, &cursor), Some(1));
    }

    #[test]
    fn a_cursor_survives_messages_being_inserted_before_it() {
        let messages = vec![user("a"), user("b"), user("c")];
        let times = spaced(3);
        let cursor = cursor_at(&messages, &times, 1).unwrap();

        let mut moved = vec![user("repair"), user("repair2")];
        moved.extend(messages);
        let mut moved_times = vec![times[0]; 2];
        moved_times.extend(times);
        assert_eq!(locate(&moved, &moved_times, &cursor), Some(3));
    }

    #[test]
    fn a_cursor_survives_every_timestamp_being_rewritten() {
        // What compaction does: the kept tail is restamped with one new time.
        let messages = vec![user("summary"), user("kept-1"), user("kept-2")];
        let cursor = cursor_at(&[user("old"), user("kept-1")], &spaced(2), 1).unwrap();
        let restamped = vec![Utc::now(); 3];
        assert_eq!(locate(&messages, &restamped, &cursor), Some(1));
    }

    #[test]
    fn a_cursor_for_a_message_that_is_gone_is_not_found() {
        let cursor = cursor_at(&[user("folded into a summary")], &spaced(1), 0).unwrap();
        let messages = vec![user("summary"), user("kept")];
        assert_eq!(locate(&messages, &spaced(2), &cursor), None);
    }

    #[test]
    fn a_digest_depends_on_the_content_and_is_repeatable() {
        assert_eq!(message_digest(&user("a")), message_digest(&user("a")));
        assert_ne!(message_digest(&user("a")), message_digest(&user("b")));
        assert_ne!(message_digest(&call("x")), message_digest(&result("x")));
        assert_eq!(message_digest(&user("a")).len(), DIGEST_HEX_LEN);
    }

    #[test]
    fn a_cursor_round_trips_through_json() {
        let cursor = cursor_at(&[user("a")], &[Utc::now()], 0).unwrap();
        let wire = serde_json::to_value(&cursor).unwrap();
        assert!(wire["ts"].is_string() && wire["digest"].is_string() && wire["index"].is_u64());
        assert_eq!(serde_json::from_value::<HistoryCursor>(wire).unwrap(), cursor);
    }
}
