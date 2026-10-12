//! What a worker tells its supervisor it is busy with.
//!
//! The supervisor's idle reaper stops a worker only when it has been idle for an hour, and "idle"
//! means all three of these are zero: no turn running, no background task or delegation running,
//! no wakeup waiting to fire. The worker is the only party that knows, so it measures and reports;
//! the supervisor never needs to know a user's schedule.

use std::future::Future;
use std::time::Duration;

use drift_link::protocol::Busy;
use tokio_util::sync::CancellationToken;

use crate::acp_server::ServerState;

/// How often the worker re-measures. A change is sent at once; the supervisor acts on an hour of
/// idleness, so half a second of lag cannot matter.
pub(crate) const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

/// What the agent in `state` is doing right now.
pub(crate) async fn snapshot(state: &ServerState) -> Busy {
    // One entry per prompt turn or `!command` in flight; removed when the turn ends.
    let turns = state.cancellations.lock().await.len() as u32;
    let work = state.session_manager.running_work().await;
    Busy { turns, background_tasks: work.background_tasks, pending_wakeups: work.pending_wakeups }
}

/// Samples with `sample` every `interval` and passes `report` each value that differs from the one
/// before, until `stop`. The first sample is always reported, so the supervisor learns the starting
/// state without waiting for a change.
pub(crate) async fn run_reporter<S, Fut>(
    mut sample: S,
    report: impl Fn(Busy),
    interval: Duration,
    stop: CancellationToken,
) where
    S: FnMut() -> Fut,
    Fut: Future<Output = Busy>,
{
    let mut last: Option<Busy> = None;
    loop {
        let now = sample().await;
        if last != Some(now) {
            report(now);
            last = Some(now);
        }
        tokio::select! {
            () = stop.cancelled() => return,
            () = tokio::time::sleep(interval) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use drift_core::SCHEDULE_WAKEUP_KIND;

    use super::*;
    use crate::acp_server::{CancelToken, tests_support};

    // ---- snapshot ---------------------------------------------------------------------------

    #[tokio::test]
    async fn a_fresh_agent_is_idle() {
        let state = tests_support::state();
        assert_eq!(snapshot(&state).await, Busy::default());
        assert!(snapshot(&state).await.is_idle());
    }

    #[tokio::test]
    async fn a_turn_in_flight_counts_until_it_is_removed() {
        let state = tests_support::state();
        state.cancellations.lock().await.insert("s1".into(), CancelToken::default());
        state.cancellations.lock().await.insert("s2".into(), CancelToken::default());
        assert_eq!(snapshot(&state).await, Busy { turns: 2, ..Busy::default() });
        state.cancellations.lock().await.remove("s1");
        state.cancellations.lock().await.remove("s2");
        assert!(snapshot(&state).await.is_idle());
    }

    #[tokio::test]
    async fn background_tasks_and_wakeups_are_reported_in_their_own_fields() {
        let state = tests_support::state();
        let s = state.session_manager.create_session("t".into()).await;
        state.session_manager.register_background_task(&s.id, "web_crawl", "a".into()).await;
        state
            .session_manager
            .register_background_task(&s.id, SCHEDULE_WAKEUP_KIND, "w".into())
            .await;
        state
            .session_manager
            .register_background_task(&s.id, SCHEDULE_WAKEUP_KIND, "w2".into())
            .await;
        assert_eq!(
            snapshot(&state).await,
            Busy { turns: 0, background_tasks: 1, pending_wakeups: 2 }
        );
    }

    #[tokio::test]
    async fn all_three_kinds_at_once_are_all_reported() {
        let state = tests_support::state();
        let s = state.session_manager.create_session("t".into()).await;
        state.cancellations.lock().await.insert(s.id.0.clone(), CancelToken::default());
        state.session_manager.register_background_task(&s.id, "web_crawl", "a".into()).await;
        state
            .session_manager
            .register_background_task(&s.id, SCHEDULE_WAKEUP_KIND, "w".into())
            .await;
        let b = snapshot(&state).await;
        assert_eq!(b, Busy { turns: 1, background_tasks: 1, pending_wakeups: 1 });
        assert!(!b.is_idle());
    }

    // ---- the reporter -----------------------------------------------------------------------

    type Reports = Arc<Mutex<Vec<Busy>>>;

    fn recorder() -> (Reports, impl Fn(Busy)) {
        let seen: Reports = Arc::default();
        let sink = Arc::clone(&seen);
        (seen, move |b| sink.lock().unwrap().push(b))
    }

    fn busy(turns: u32) -> Busy {
        Busy { turns, ..Busy::default() }
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_sample_is_reported_even_when_idle() {
        let (seen, report) = recorder();
        let stop = CancellationToken::new();
        let task = tokio::spawn(run_reporter(
            || async { Busy::default() },
            report,
            Duration::from_secs(1),
            stop.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(10)).await;
        stop.cancel();
        task.await.unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![Busy::default()]);
    }

    #[tokio::test(start_paused = true)]
    async fn only_changes_are_reported_not_every_sample() {
        let (seen, report) = recorder();
        let value = Arc::new(Mutex::new(busy(0)));
        let v = Arc::clone(&value);
        let stop = CancellationToken::new();
        let task = tokio::spawn(run_reporter(
            move || {
                let v = Arc::clone(&v);
                async move { *v.lock().unwrap() }
            },
            report,
            Duration::from_secs(1),
            stop.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(3500)).await; // 4 identical samples
        *value.lock().unwrap() = busy(1);
        tokio::time::sleep(Duration::from_millis(3000)).await; // 3 more, all busy(1)
        *value.lock().unwrap() = busy(0);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        stop.cancel();
        task.await.unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![busy(0), busy(1), busy(0)]);
    }

    #[tokio::test(start_paused = true)]
    async fn going_back_to_an_earlier_value_is_a_change() {
        let (seen, report) = recorder();
        let script = Arc::new(Mutex::new(vec![busy(2), busy(1), busy(2), busy(2)].into_iter()));
        let s = Arc::clone(&script);
        let stop = CancellationToken::new();
        let stop2 = stop.clone();
        let task = tokio::spawn(run_reporter(
            move || {
                let s = Arc::clone(&s);
                let stop = stop2.clone();
                async move {
                    let next = s.lock().unwrap().next();
                    next.unwrap_or_else(|| {
                        stop.cancel();
                        busy(2)
                    })
                }
            },
            report,
            Duration::from_secs(1),
            stop,
        ));
        task.await.unwrap();
        assert_eq!(*seen.lock().unwrap(), vec![busy(2), busy(1), busy(2)]);
    }

    #[tokio::test(start_paused = true)]
    async fn the_reporter_stops_promptly_when_asked() {
        let (_seen, report) = recorder();
        let stop = CancellationToken::new();
        let task = tokio::spawn(run_reporter(
            || async { Busy::default() },
            report,
            Duration::from_secs(3600),
            stop.clone(),
        ));
        tokio::time::sleep(Duration::from_millis(1)).await;
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .expect("must not wait out the interval")
            .unwrap();
    }
}
