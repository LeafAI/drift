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
//! - `_cc.leafai/session/history` returns the page before a cursor, in the
//!   response itself rather than as notifications, so a client can put it in
//!   front of what it has without sorting it out from live updates.
//!
//! A client that sends neither gets the whole history, as before.
//!
//! This module holds what can be tested without a server: reading the
//! requests, shaping the answers, and [`LoadGate`], which keeps a connection's
//! requests for one session in order now that loads no longer run one at a
//! time.

use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex};

use drift_core::{HistoryCursor, HistoryPage, HistoryRange};
use serde_json::{Map, Value, json};
use tokio::sync::watch;

pub(crate) const SESSION_HISTORY_METHOD: &str = "_cc.leafai/session/history";
pub(crate) const SESSION_HISTORY_CAPABILITY: &str = "cc.leafai/sessionHistory";
pub(crate) const HISTORY_LIMIT_META_KEY: &str = "cc.leafai/historyLimit";
pub(crate) const HISTORY_SINCE_META_KEY: &str = "cc.leafai/historySince";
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
        "page": SESSION_HISTORY_METHOD,
        "maxLimit": MAX_HISTORY_LIMIT,
    })
}

/// The part of its history a `session/load` asked for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LoadHistory {
    pub limit: usize,
    pub since: Option<HistoryCursor>,
}

impl LoadHistory {
    /// Reads a `session/load` request's `_meta`. `Ok(None)` when it asks for
    /// no limit, which is every client that predates this.
    pub(crate) fn from_meta(meta: Option<&Map<String, Value>>) -> Result<Option<Self>, String> {
        let Some(limit) = meta.and_then(|m| m.get(HISTORY_LIMIT_META_KEY)) else {
            return Ok(None);
        };
        let limit = parse_limit(limit, HISTORY_LIMIT_META_KEY)?;
        let since = match meta.and_then(|m| m.get(HISTORY_SINCE_META_KEY)) {
            None | Some(Value::Null) => None,
            Some(value) => Some(parse_cursor(value, HISTORY_SINCE_META_KEY)?),
        };
        Ok(Some(Self { limit, since }))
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
    details.insert("returned".into(), json!(page.messages.len()));
    details.insert("total".into(), json!(page.total));
    details
}

/// Keeps one connection's requests for a session in the order they arrived.
///
/// `session/load` runs off the connection's dispatch loop, so that one long
/// load does not hold up every other session's. A request for the *same*
/// session that arrived behind it must still see it finished: a prompt whose
/// output would otherwise land in the middle of the replay, or a close that
/// would run before the load it follows and leave the session open.
///
/// Both methods are called from the dispatch loop, which is what puts their
/// calls in arrival order; what they return is awaited wherever the work runs.
#[derive(Clone, Default)]
pub(crate) struct LoadGate {
    state: Arc<Mutex<GateState>>,
}

#[derive(Default)]
struct GateState {
    next_serial: u64,
    /// The newest load in flight for each session.
    loads: HashMap<String, InFlight>,
}

struct InFlight {
    serial: u64,
    /// Closes when the load ends, however it ends.
    done: watch::Receiver<()>,
}

/// One load's place in line. The line moves on when this is dropped.
pub(crate) struct LoadTurn {
    gate: LoadGate,
    session: String,
    serial: u64,
    previous: Option<watch::Receiver<()>>,
    _done: watch::Sender<()>,
}

impl LoadGate {
    /// Takes the next place in line for loading `session`.
    pub(crate) fn begin(&self, session: &str) -> LoadTurn {
        let (done_tx, done_rx) = watch::channel(());
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.next_serial += 1;
        let serial = state.next_serial;
        let previous = state
            .loads
            .insert(session.to_string(), InFlight { serial, done: done_rx })
            .map(|load| load.done);
        LoadTurn {
            gate: self.clone(),
            session: session.to_string(),
            serial,
            previous,
            _done: done_tx,
        }
    }

    /// Resolves once every load of `session` begun before this call has ended.
    /// At once, if there is none.
    pub(crate) fn settled(
        &self,
        session: &str,
    ) -> impl Future<Output = ()> + Send + 'static + use<> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let in_flight = state.loads.get(session).map(|load| load.done.clone());
        async move {
            if let Some(done) = in_flight {
                wait_until_closed(done).await;
            }
        }
    }
}

impl LoadTurn {
    /// Waits for the load of the same session that was ahead of this one.
    pub(crate) async fn reached(&mut self) {
        if let Some(previous) = self.previous.take() {
            wait_until_closed(previous).await;
        }
    }
}

impl Drop for LoadTurn {
    fn drop(&mut self) {
        let mut state = self.gate.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.loads.get(&self.session).is_some_and(|load| load.serial == self.serial) {
            state.loads.remove(&self.session);
        }
    }
}

/// Nothing is ever sent on these channels: the only event is the sender going away.
async fn wait_until_closed(mut done: watch::Receiver<()>) {
    while done.changed().await.is_ok() {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt;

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
        assert_eq!(read(json!(32)), Ok(Some(LoadHistory { limit: 32, since: None })));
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
        assert!(matches!(LoadHistory { limit: 8, since: None }.range(), HistoryRange::Newest));

        let malformed =
            meta(json!({ HISTORY_LIMIT_META_KEY: 8, HISTORY_SINCE_META_KEY: { "ts": 1 } }));
        let error = LoadHistory::from_meta(Some(&malformed)).unwrap_err();
        assert!(error.contains(HISTORY_SINCE_META_KEY), "{error}");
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
            window: drift_core::HistoryWindow {
                start: 4,
                end: 5,
                has_more: true,
                cursor: Some(cursor),
            },
            total: 5,
        };
        let details = Value::Object(page_details(&page));
        assert_eq!(details["hasMore"], true);
        assert_eq!(details["returned"], 1);
        assert_eq!(details["total"], 5);
        assert_eq!(details["cursor"], cursor_json());

        let empty = HistoryPage {
            messages: vec![],
            window: drift_core::HistoryWindow { start: 0, end: 0, has_more: false, cursor: None },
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

    // ---- LoadGate -------------------------------------------------------------------

    /// Whether a future is done without being waited for.
    fn ready(future: impl Future<Output = ()>) -> bool {
        future.now_or_never().is_some()
    }

    #[test]
    fn a_session_with_no_load_in_flight_holds_nothing_up() {
        let gate = LoadGate::default();
        assert!(ready(gate.settled("s")));
        assert!(ready(gate.begin("s").reached()), "the first load has nobody ahead of it");
    }

    #[test]
    fn a_request_behind_a_load_waits_for_it_and_only_for_its_own_session() {
        let gate = LoadGate::default();
        let load = gate.begin("s");
        let behind = gate.settled("s");
        assert!(ready(gate.settled("other")), "another session's requests go straight through");
        let mut behind = Box::pin(behind);
        assert!(behind.as_mut().now_or_never().is_none(), "the load is still running");
        drop(load);
        assert!(behind.as_mut().now_or_never().is_some());
        assert!(ready(gate.settled("s")), "and nothing is left behind afterwards");
    }

    #[test]
    fn loads_of_one_session_take_turns_in_the_order_they_began() {
        let gate = LoadGate::default();
        let first = gate.begin("s");
        let mut second = gate.begin("s");
        let mut third = gate.begin("s");

        let mut second_turn = Box::pin(second.reached());
        assert!(second_turn.as_mut().now_or_never().is_none());
        drop(first);
        assert!(second_turn.as_mut().now_or_never().is_some());
        drop(second_turn);

        let mut third_turn = Box::pin(third.reached());
        assert!(third_turn.as_mut().now_or_never().is_none(), "the second has not finished");
        // A request arriving now is behind the third load, the newest.
        let mut behind = Box::pin(gate.settled("s"));
        drop(second);
        assert!(third_turn.as_mut().now_or_never().is_some());
        drop(third_turn);
        assert!(behind.as_mut().now_or_never().is_none());
        drop(third);
        assert!(behind.as_mut().now_or_never().is_some());
    }

    #[test]
    fn a_load_that_ends_early_does_not_forget_a_newer_one() {
        let gate = LoadGate::default();
        let first = gate.begin("s");
        let second = gate.begin("s");
        drop(first);
        let mut behind = Box::pin(gate.settled("s"));
        assert!(behind.as_mut().now_or_never().is_none(), "the second load is still running");
        drop(second);
        assert!(behind.as_mut().now_or_never().is_some());
        assert!(gate.state.lock().unwrap().loads.is_empty());
    }

    #[tokio::test]
    async fn a_waiting_request_is_woken_when_the_load_ends_on_another_task() {
        let gate = LoadGate::default();
        let load = gate.begin("s");
        let behind = tokio::spawn(gate.settled("s"));
        tokio::task::yield_now().await;
        assert!(!behind.is_finished());
        drop(load);
        tokio::time::timeout(std::time::Duration::from_secs(5), behind)
            .await
            .expect("woken")
            .unwrap();
    }
}
