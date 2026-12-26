//! Loading only the end of a session's history, and paging back through the rest.
//!
//! Two drift extensions to ACP, both opt-in:
//!
//! - `session/load` with `_meta["cc.leafai/historyLimit"] = N` replays only the
//!   last `N` messages. The response's `_meta.history` says whether there are
//!   more and carries the cursor naming the oldest message replayed.
//!   `_meta["cc.leafai/historySince"] = <cursor>` widens that to reach back to
//!   a message the client was already showing, for loading a session again
//!   without losing what was on screen.
//!   `_meta["cc.leafai/historyInline"] = true` puts the messages in the response
//!   instead, and `_meta["cc.leafai/historyAfter"] = <cursor>` then asks for only
//!   what came after a message: how a client that lost its connection goes on
//!   from where it was cut off.
//! - `_cc.leafai/session/checkpoint` tells a client that asked for it
//!   (`_meta["cc.leafai/historyCheckpoints"]` on `initialize`) where the history
//!   stands as a turn starts and ends: the cursor to go on from.
//! - `_cc.leafai/session/history` returns the page before a cursor, in the
//!   response itself rather than as notifications, so a client can put it in
//!   front of what it has without sorting it out from live updates.
//!
//! A client that sends neither gets the whole history, as before.
//!
//! This module holds what can be tested without a server: reading the
//! requests and shaping the answers.

use drift_core::{HistoryCursor, HistoryPage, HistoryRange};
use serde_json::{Map, Value, json};

pub(crate) const SESSION_HISTORY_METHOD: &str = "_cc.leafai/session/history";
pub(crate) const SESSION_HISTORY_CAPABILITY: &str = "cc.leafai/sessionHistory";
pub(crate) const HISTORY_LIMIT_META_KEY: &str = "cc.leafai/historyLimit";
pub(crate) const HISTORY_SINCE_META_KEY: &str = "cc.leafai/historySince";
pub(crate) const HISTORY_INLINE_META_KEY: &str = "cc.leafai/historyInline";
pub(crate) const HISTORY_AFTER_META_KEY: &str = "cc.leafai/historyAfter";
pub(crate) const HISTORY_CHECKPOINTS_META_KEY: &str = "cc.leafai/historyCheckpoints";
pub(crate) const SESSION_CHECKPOINT_METHOD: &str = "_cc.leafai/session/checkpoint";
/// Carried by each replayed message chunk of a paged history: when the message was recorded.
pub(crate) const TIMESTAMP_META_KEY: &str = "cc.leafai/timestamp";
/// The key of the paging details in a `session/load` response's `_meta`.
pub(crate) const HISTORY_META_KEY: &str = "history";

/// The most messages one request may ask for. A larger limit is lowered to it.
pub(crate) const MAX_HISTORY_LIMIT: usize = 1000;
/// The page size of `_cc.leafai/session/history` when the request names none.
pub(crate) const DEFAULT_PAGE_LIMIT: usize = 32;

/// What `initialize` advertises under [`SESSION_HISTORY_CAPABILITY`].
pub(crate) fn capability() -> Value {
    json!({
        "version": 1,
        "limit": HISTORY_LIMIT_META_KEY,
        "since": HISTORY_SINCE_META_KEY,
        "inline": HISTORY_INLINE_META_KEY,
        "after": HISTORY_AFTER_META_KEY,
        "checkpoints": HISTORY_CHECKPOINTS_META_KEY,
        "page": SESSION_HISTORY_METHOD,
        "maxLimit": MAX_HISTORY_LIMIT,
    })
}

/// The part of its history a `session/load` asked for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LoadHistory {
    pub limit: usize,
    pub since: Option<HistoryCursor>,
    /// The newest message the client has: send only what came after it.
    pub after: Option<HistoryCursor>,
    /// Put the messages in the response rather than in notifications.
    pub inline: bool,
}

impl LoadHistory {
    /// Reads a `session/load` request's `_meta`. `Ok(None)` when it asks for
    /// no limit, which is every client that predates this.
    pub(crate) fn from_meta(meta: Option<&Map<String, Value>>) -> Result<Option<Self>, String> {
        let Some(limit) = meta.and_then(|m| m.get(HISTORY_LIMIT_META_KEY)) else {
            return Ok(None);
        };
        let limit = parse_limit(limit, HISTORY_LIMIT_META_KEY)?;
        let cursor = |key: &str| match meta.and_then(|m| m.get(key)) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => parse_cursor(value, key).map(Some),
        };
        let since = cursor(HISTORY_SINCE_META_KEY)?;
        let after = cursor(HISTORY_AFTER_META_KEY)?;
        let inline = meta.and_then(|m| m.get(HISTORY_INLINE_META_KEY)) == Some(&json!(true));
        if after.is_some() && !inline {
            return Err(format!("{HISTORY_AFTER_META_KEY} needs {HISTORY_INLINE_META_KEY}"));
        }
        Ok(Some(Self { limit, since, after, inline }))
    }

    pub(crate) fn range(&self) -> HistoryRange<'_> {
        match &self.since {
            Some(cursor) => HistoryRange::NewestSince(cursor),
            None => HistoryRange::Newest,
        }
    }
}

/// The parameters of `_cc.leafai/session/history`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PageRequest {
    pub session_id: String,
    /// The oldest message the client has. Absent: the newest page.
    pub before: Option<HistoryCursor>,
    pub limit: usize,
}

impl PageRequest {
    pub(crate) fn from_params(params: &Value) -> Result<Self, String> {
        let session_id = params
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or("sessionId is required")?
            .to_string();
        let before = match params.get("before") {
            None | Some(Value::Null) => None,
            Some(value) => Some(parse_cursor(value, "before")?),
        };
        let limit = match params.get("limit") {
            None | Some(Value::Null) => DEFAULT_PAGE_LIMIT,
            Some(value) => parse_limit(value, "limit")?,
        };
        Ok(Self { session_id, before, limit })
    }

    pub(crate) fn range(&self) -> HistoryRange<'_> {
        match &self.before {
            Some(cursor) => HistoryRange::Before(cursor),
            None => HistoryRange::Newest,
        }
    }
}

fn parse_limit(value: &Value, name: &str) -> Result<usize, String> {
    match value.as_u64() {
        Some(n) if n >= 1 => Ok(usize::try_from(n).unwrap_or(usize::MAX).min(MAX_HISTORY_LIMIT)),
        _ => Err(format!("{name} must be a whole number of at least 1")),
    }
}

fn parse_cursor(value: &Value, name: &str) -> Result<HistoryCursor, String> {
    serde_json::from_value(value.clone())
        .map_err(|_| format!("{name} must be a history cursor ({{index, ts, digest}})"))
}

/// Where a page lies in its session's history, as sent to a client: in the
/// `session/load` response's `_meta.history`, and at the top level of a
/// `_cc.leafai/session/history` result.
pub(crate) fn page_details(page: &HistoryPage) -> Map<String, Value> {
    let mut details = Map::new();
    details.insert("hasMore".into(), json!(page.window.has_more));
    details.insert("cursor".into(), json!(page.window.cursor));
    details.insert("end".into(), json!(page.end));
    details.insert("returned".into(), json!(page.messages.len()));
    details.insert("total".into(), json!(page.total));
    details
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cursor_json() -> Value {
        json!({ "index": 4, "ts": "2026-01-02T03:04:05Z", "digest": "abc123" })
    }

    fn meta(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn a_load_without_a_limit_asks_for_everything() {
        assert_eq!(LoadHistory::from_meta(None), Ok(None));
        let unrelated = meta(json!({ "cc.leafai/activeOnly": true }));
        assert_eq!(LoadHistory::from_meta(Some(&unrelated)), Ok(None));
        // A cursor alone limits nothing: it only widens a limit.
        let since_only = meta(json!({ HISTORY_SINCE_META_KEY: cursor_json() }));
        assert_eq!(LoadHistory::from_meta(Some(&since_only)), Ok(None));
    }

    #[test]
    fn a_load_limit_is_read_and_capped() {
        let read = |limit: Value| {
            LoadHistory::from_meta(Some(&meta(json!({ HISTORY_LIMIT_META_KEY: limit }))))
        };
        assert_eq!(
            read(json!(32)),
            Ok(Some(LoadHistory { limit: 32, since: None, after: None, inline: false }))
        );
        assert_eq!(read(json!(1)).unwrap().unwrap().limit, 1);
        assert_eq!(read(json!(5_000_000)).unwrap().unwrap().limit, MAX_HISTORY_LIMIT);
        assert_eq!(read(json!(u64::MAX)).unwrap().unwrap().limit, MAX_HISTORY_LIMIT);
    }

    #[test]
    fn a_load_limit_that_is_not_a_positive_whole_number_is_refused() {
        for bad in [json!(0), json!(-1), json!(1.5), json!("32"), json!(true), json!(null)] {
            let request = meta(json!({ HISTORY_LIMIT_META_KEY: bad }));
            let error = LoadHistory::from_meta(Some(&request)).unwrap_err();
            assert!(error.contains(HISTORY_LIMIT_META_KEY), "{error}");
        }
    }

    #[test]
    fn a_load_carries_the_cursor_it_must_reach_back_to() {
        let request =
            meta(json!({ HISTORY_LIMIT_META_KEY: 8, HISTORY_SINCE_META_KEY: cursor_json() }));
        let load = LoadHistory::from_meta(Some(&request)).unwrap().unwrap();
        assert_eq!(load.since.as_ref().map(|c| c.index), Some(4));
        assert!(matches!(load.range(), HistoryRange::NewestSince(_)));
        assert_eq!(load.after, None);

        let malformed =
            meta(json!({ HISTORY_LIMIT_META_KEY: 8, HISTORY_SINCE_META_KEY: { "ts": 1 } }));
        let error = LoadHistory::from_meta(Some(&malformed)).unwrap_err();
        assert!(error.contains(HISTORY_SINCE_META_KEY), "{error}");
    }

    #[test]
    fn a_load_can_go_on_after_a_cursor_with_the_messages_in_the_response() {
        let read = |value: Value| LoadHistory::from_meta(Some(&meta(value)));
        let inline = read(json!({ HISTORY_LIMIT_META_KEY: 8, HISTORY_INLINE_META_KEY: true }));
        assert!(matches!(inline, Ok(Some(LoadHistory { inline: true, after: None, .. }))));
        let after = json!({ HISTORY_LIMIT_META_KEY: 8, HISTORY_INLINE_META_KEY: true,
                            HISTORY_AFTER_META_KEY: cursor_json() });
        assert_eq!(read(after).unwrap().unwrap().after.map(|c| c.index), Some(4));
        let streamed = json!({ HISTORY_LIMIT_META_KEY: 8, HISTORY_AFTER_META_KEY: cursor_json() });
        assert!(read(streamed).unwrap_err().contains(HISTORY_INLINE_META_KEY));
        let malformed = json!({ HISTORY_LIMIT_META_KEY: 8, HISTORY_INLINE_META_KEY: true,
                                HISTORY_AFTER_META_KEY: "yesterday" });
        assert!(read(malformed).unwrap_err().contains(HISTORY_AFTER_META_KEY));
    }

    #[test]
    fn a_page_request_names_its_session_and_defaults_the_rest() {
        let page = PageRequest::from_params(&json!({ "sessionId": "s1" })).unwrap();
        assert_eq!(page.session_id, "s1");
        assert_eq!(page.limit, DEFAULT_PAGE_LIMIT);
        assert!(matches!(page.range(), HistoryRange::Newest));

        let page = PageRequest::from_params(
            &json!({ "sessionId": "s1", "before": cursor_json(), "limit": 5 }),
        )
        .unwrap();
        assert_eq!(page.limit, 5);
        assert!(matches!(page.range(), HistoryRange::Before(c) if c.digest == "abc123"));
    }

    #[test]
    fn a_malformed_page_request_says_what_is_wrong() {
        let refused = |params: Value| PageRequest::from_params(&params).unwrap_err();
        assert!(refused(json!({})).contains("sessionId"));
        assert!(refused(json!({ "sessionId": "  " })).contains("sessionId"));
        assert!(refused(json!({ "sessionId": 7 })).contains("sessionId"));
        assert!(refused(json!({ "sessionId": "s", "limit": 0 })).contains("limit"));
        assert!(refused(json!({ "sessionId": "s", "before": "yesterday" })).contains("before"));
        assert!(refused(json!({ "sessionId": "s", "before": { "index": 1 } })).contains("before"));
    }

    #[test]
    fn page_details_describe_the_page() {
        let cursor: HistoryCursor = serde_json::from_value(cursor_json()).unwrap();
        let page = HistoryPage {
            messages: vec![aisdk::core::messages::Message::User("hi".into())],
            times: vec![],
            window: drift_core::HistoryWindow {
                start: 4,
                end: 5,
                has_more: true,
                cursor: Some(cursor),
            },
            end: None,
            total: 5,
        };
        let details = Value::Object(page_details(&page));
        assert_eq!(details["hasMore"], true);
        assert_eq!(details["returned"], 1);
        assert_eq!(details["total"], 5);
        assert_eq!(details["cursor"], cursor_json());

        let empty = HistoryPage {
            messages: vec![],
            times: vec![],
            window: drift_core::HistoryWindow { start: 0, end: 0, has_more: false, cursor: None },
            end: None,
            total: 0,
        };
        assert_eq!(Value::Object(page_details(&empty))["cursor"], Value::Null);
    }

    #[test]
    fn the_capability_names_the_keys_and_the_method() {
        let advertised = capability();
        assert_eq!(advertised["limit"], HISTORY_LIMIT_META_KEY);
        assert_eq!(advertised["since"], HISTORY_SINCE_META_KEY);
        assert_eq!(advertised["page"], SESSION_HISTORY_METHOD);
        assert_eq!(advertised["maxLimit"], MAX_HISTORY_LIMIT);
    }
}
