//! Failed-login throttling.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Limits for failed logins. After `max_failures` failures within `window`,
/// further attempts for that key are refused until the lockout expires; each
/// repeated lockout doubles the penalty up to `max_lockout`.
#[derive(Debug, Clone, Copy)]
pub struct ThrottlePolicy {
    pub max_failures: u32,
    pub window: Duration,
    pub base_lockout: Duration,
    pub max_lockout: Duration,
}

impl Default for ThrottlePolicy {
    fn default() -> Self {
        Self {
            max_failures: 5,
            window: Duration::from_secs(15 * 60),
            base_lockout: Duration::from_secs(30),
            max_lockout: Duration::from_secs(60 * 60),
        }
    }
}

#[derive(Debug, Default, Clone)]
struct Bucket {
    failures: u32,
    window_start: Option<Instant>,
    locked_until: Option<Instant>,
    lockouts: u32,
    /// Attempts admitted by [`Throttle::try_reserve`] and not yet settled.
    in_flight: u32,
    /// Last time anything touched this bucket; the eviction tiebreaker.
    touched: Option<Instant>,
}

/// Why [`Throttle::try_reserve`] refused an attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused {
    pub retry_after: Duration,
}

/// Tracks failed logins by an arbitrary string key (a username, or an IP).
///
/// Attempts are *reserved* before the (slow) password check and *settled*
/// after it. Counting only settled failures would let N concurrent guesses
/// all pass the "not locked yet" check before any of them failed, so the
/// effective limit would be N rather than `max_failures`.
#[derive(Debug)]
pub struct Throttle {
    policy: ThrottlePolicy,
    capacity: usize,
    buckets: Mutex<HashMap<String, Bucket>>,
}

/// Default cap on tracked keys, so an attacker cycling usernames/IPs cannot
/// grow the table without bound.
pub const MAX_TRACKED_KEYS: usize = 10_000;

/// How long to tell a caller to wait when it was refused for concurrency
/// (too many attempts in flight) rather than a lockout.
const IN_FLIGHT_RETRY: Duration = Duration::from_secs(1);

impl Throttle {
    pub fn new(policy: ThrottlePolicy) -> Self {
        Self::with_capacity(policy, MAX_TRACKED_KEYS)
    }

    pub fn with_capacity(policy: ThrottlePolicy, capacity: usize) -> Self {
        Self { policy, capacity: capacity.max(1), buckets: Mutex::new(HashMap::new()) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Bucket>> {
        self.buckets.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Returns how long `key` must wait, or `None` if it may attempt now.
    pub fn retry_after(&self, key: &str, now: Instant) -> Option<Duration> {
        self.lock()
            .get(key)
            .and_then(|b| b.locked_until)
            .and_then(|until| until.checked_duration_since(now))
            .filter(|d| !d.is_zero())
    }

    /// Admits one attempt for `key`, or refuses it.
    ///
    /// Refused when `key` is locked, or when the attempts already admitted
    /// but not yet settled would, if they all failed, reach the lockout
    /// threshold. A refused call changes nothing; an admitted one must be
    /// followed by exactly one [`settle`](Self::settle) or
    /// [`release`](Self::release).
    pub fn try_reserve(&self, key: &str, now: Instant) -> Result<(), Refused> {
        let mut buckets = self.lock();
        if let Some(b) = buckets.get(key) {
            if let Some(wait) =
                b.locked_until.and_then(|u| u.checked_duration_since(now)).filter(|d| !d.is_zero())
            {
                return Err(Refused { retry_after: wait });
            }
            let window_live =
                b.window_start.is_some_and(|s| now.duration_since(s) <= self.policy.window);
            let counted = if window_live { b.failures } else { 0 };
            if counted + b.in_flight >= self.policy.max_failures {
                return Err(Refused { retry_after: IN_FLIGHT_RETRY });
            }
        } else if !self.make_room(&mut buckets, now) {
            // Full of keys that cannot be dropped without losing a lockout or
            // an attempt in progress. Failing closed is the only safe answer.
            return Err(Refused { retry_after: IN_FLIGHT_RETRY });
        }
        let b = buckets.entry(key.to_string()).or_default();
        b.in_flight += 1;
        b.touched = Some(now);
        Ok(())
    }

    /// Ends a reservation without counting it as a failure (the attempt never
    /// reached the password check).
    pub fn release(&self, key: &str) {
        if let Some(b) = self.lock().get_mut(key) {
            b.in_flight = b.in_flight.saturating_sub(1);
        }
    }

    /// Ends a reservation with the attempt's result.
    pub fn settle(&self, key: &str, success: bool, now: Instant) {
        self.release(key);
        if success {
            self.record_success(key);
        } else {
            self.record_failure(key, now);
        }
    }

    /// Records a failed attempt for `key`.
    pub fn record_failure(&self, key: &str, now: Instant) {
        let mut buckets = self.lock();
        if !buckets.contains_key(key) && !self.make_room(&mut buckets, now) {
            return;
        }
        let b = buckets.entry(key.to_string()).or_default();
        b.touched = Some(now);
        let window_expired =
            b.window_start.is_none_or(|s| now.duration_since(s) > self.policy.window);
        if window_expired {
            b.failures = 0;
            b.window_start = Some(now);
        }
        b.failures += 1;
        if b.failures >= self.policy.max_failures {
            let factor = 1u32.checked_shl(b.lockouts).unwrap_or(u32::MAX);
            let lockout = self
                .policy
                .base_lockout
                .checked_mul(factor)
                .unwrap_or(self.policy.max_lockout)
                .min(self.policy.max_lockout);
            b.locked_until = Some(now + lockout);
            b.lockouts = b.lockouts.saturating_add(1);
            b.failures = 0;
            b.window_start = None;
        }
    }

    /// Clears the failure count for `key` after a successful login. The
    /// escalation level (`lockouts`) is deliberately kept so an attacker who
    /// happens to guess once cannot reset the backoff for their next burst.
    pub fn record_success(&self, key: &str) {
        if let Some(b) = self.lock().get_mut(key) {
            b.failures = 0;
            b.window_start = None;
        }
    }

    /// Attempts admitted for `key` and not yet settled or released.
    pub fn in_flight(&self, key: &str) -> u32 {
        self.lock().get(key).map_or(0, |b| b.in_flight)
    }

    /// Failures currently counted against `key` (for tests and diagnostics).
    pub fn failures(&self, key: &str) -> u32 {
        self.lock().get(key).map_or(0, |b| b.failures)
    }

    /// Frees one slot for a new key if the table is full.
    ///
    /// First drops buckets that no longer matter at all. If that is not
    /// enough it evicts the *least valuable* live bucket -- fewest lockouts,
    /// then least recently touched -- so a flood of throwaway keys cannot
    /// stop a real key from being tracked. A locked bucket or one with an
    /// attempt in progress is never evicted; returns `false` if nothing else
    /// is left to drop.
    fn make_room(&self, buckets: &mut HashMap<String, Bucket>, now: Instant) -> bool {
        if buckets.len() < self.capacity {
            return true;
        }
        buckets.retain(|_, b| Self::still_relevant(b, now, self.policy.window));
        if buckets.len() < self.capacity {
            return true;
        }
        let victim = buckets
            .iter()
            .filter(|(_, b)| b.in_flight == 0 && !b.locked_until.is_some_and(|u| u > now))
            .min_by_key(|(_, b)| (b.lockouts, b.touched))
            .map(|(k, _)| k.clone());
        match victim {
            Some(k) => {
                buckets.remove(&k);
                true
            }
            None => false,
        }
    }

    fn still_relevant(b: &Bucket, now: Instant, window: Duration) -> bool {
        // A bucket with lockout history is kept even after its lockout ends:
        // its escalation level is what stops a repeat offender from starting
        // over at the base penalty, and a flood of throwaway keys must not be
        // able to wipe that. Such buckets are only ever dropped by `make_room`'s
        // ordered eviction, after every cheaper candidate is gone.
        b.in_flight > 0
            || b.lockouts > 0
            || b.locked_until.is_some_and(|u| u > now)
            || b.window_start.is_some_and(|s| now.duration_since(s) <= window)
    }
}

/// A fixed-window cap on failed logins across *all* users and addresses.
///
/// Per-key throttles cannot stop an attacker who never repeats a key (many
/// addresses, many usernames). This bounds total guessing rate regardless,
/// and so also bounds the argon2 work failed logins can cause. The cost is
/// that a sustained flood also delays *new* logins for everyone; sessions
/// that already exist are unaffected.
#[derive(Debug)]
pub struct GlobalLimiter {
    limit: u32,
    window: Duration,
    state: Mutex<(Option<Instant>, u32)>,
}

impl GlobalLimiter {
    /// `limit == 0` disables the limiter.
    pub fn new(limit: u32, window: Duration) -> Self {
        Self { limit, window, state: Mutex::new((None, 0)) }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (Option<Instant>, u32)> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn retry_after(&self, now: Instant) -> Option<Duration> {
        if self.limit == 0 {
            return None;
        }
        let (start, count) = *self.lock();
        let start = start?;
        let end = start + self.window;
        (count >= self.limit).then(|| end.checked_duration_since(now)).flatten()
    }

    pub fn record_failure(&self, now: Instant) {
        if self.limit == 0 {
            return;
        }
        let mut st = self.lock();
        if st.0.is_none_or(|s| now.duration_since(s) >= self.window) {
            *st = (Some(now), 0);
        }
        st.1 = st.1.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    fn policy() -> ThrottlePolicy {
        ThrottlePolicy {
            max_failures: 3,
            window: Duration::from_secs(60),
            base_lockout: Duration::from_secs(10),
            max_lockout: Duration::from_secs(80),
        }
    }

    #[test]
    fn throttle_allows_until_the_limit_then_locks() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..2 {
            th.record_failure("alice", now);
            assert!(th.retry_after("alice", now).is_none());
        }
        th.record_failure("alice", now);
        let wait = th.retry_after("alice", now).expect("must be locked after 3 failures");
        assert_eq!(wait, Duration::from_secs(10));
    }

    #[test]
    fn throttle_lockout_expires() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..3 {
            th.record_failure("alice", now);
        }
        assert!(th.retry_after("alice", now + Duration::from_secs(5)).is_some());
        assert!(th.retry_after("alice", now + Duration::from_secs(11)).is_none());
    }

    #[test]
    fn repeated_lockouts_escalate_and_are_capped() {
        let th = Throttle::new(policy());
        let mut now = t0();
        let mut waits = Vec::new();
        for _ in 0..6 {
            for _ in 0..3 {
                th.record_failure("alice", now);
            }
            let w = th.retry_after("alice", now).unwrap();
            waits.push(w.as_secs());
            now += w + Duration::from_secs(1);
        }
        assert_eq!(waits, vec![10, 20, 40, 80, 80, 80], "doubles, then caps at max_lockout");
    }

    #[test]
    fn throttle_keys_are_independent() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..3 {
            th.record_failure("alice", now);
        }
        assert!(th.retry_after("alice", now).is_some());
        assert!(th.retry_after("bob", now).is_none());
    }

    #[test]
    fn failures_outside_the_window_do_not_accumulate() {
        let th = Throttle::new(policy());
        let now = t0();
        th.record_failure("alice", now);
        th.record_failure("alice", now);
        // Third failure arrives after the window: counted as the first of a new one.
        th.record_failure("alice", now + Duration::from_secs(61));
        assert!(th.retry_after("alice", now + Duration::from_secs(61)).is_none());
    }

    #[test]
    fn success_resets_failures_but_not_escalation() {
        let th = Throttle::new(policy());
        let mut now = t0();
        for _ in 0..3 {
            th.record_failure("alice", now);
        }
        now += Duration::from_secs(11);
        th.record_success("alice");
        // Two failures after a success are not enough to lock...
        th.record_failure("alice", now);
        th.record_failure("alice", now);
        assert!(th.retry_after("alice", now).is_none());
        // ...but the third locks for the *escalated* 20s, not the base 10s.
        th.record_failure("alice", now);
        assert_eq!(th.retry_after("alice", now), Some(Duration::from_secs(20)));
    }

    #[test]
    fn throttle_table_is_bounded_and_does_not_evict_locked_keys() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..3 {
            th.record_failure("victim", now);
        }
        for i in 0..(MAX_TRACKED_KEYS + 500) {
            th.record_failure(&format!("spray-{i}"), now);
        }
        assert!(
            th.retry_after("victim", now).is_some(),
            "flooding the table must not unlock an already locked key"
        );
        assert!(th.buckets.lock().unwrap().len() <= MAX_TRACKED_KEYS);
    }

    // ---- reservations ---------------------------------------------------

    #[test]
    fn concurrent_attempts_cannot_exceed_the_failure_limit() {
        let th = Throttle::new(policy()); // max_failures = 3
        let now = t0();
        for i in 0..3 {
            assert!(th.try_reserve("alice", now).is_ok(), "attempt {i} should be admitted");
        }
        // Nothing has failed yet, but three guesses are already running: a
        // fourth would be a guess beyond the limit.
        assert!(th.try_reserve("alice", now).is_err());
    }

    #[test]
    fn releasing_a_reservation_frees_its_slot_without_counting_a_failure() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..3 {
            th.try_reserve("alice", now).unwrap();
        }
        th.release("alice");
        assert!(th.try_reserve("alice", now).is_ok());
        assert_eq!(th.failures("alice"), 0);
    }

    #[test]
    fn settling_failures_locks_and_settling_a_success_does_not() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..3 {
            th.try_reserve("bob", now).unwrap();
            th.settle("bob", false, now);
        }
        assert!(th.try_reserve("bob", now).is_err(), "locked after 3 settled failures");
        assert_eq!(th.in_flight("bob"), 0);

        th.try_reserve("carol", now).unwrap();
        th.settle("carol", true, now);
        assert_eq!(th.failures("carol"), 0);
        assert_eq!(th.in_flight("carol"), 0);
    }

    #[test]
    fn a_refused_reservation_changes_nothing() {
        let th = Throttle::new(policy());
        let now = t0();
        for _ in 0..3 {
            th.try_reserve("alice", now).unwrap();
        }
        let before = th.in_flight("alice");
        assert!(th.try_reserve("alice", now).is_err());
        assert_eq!(th.in_flight("alice"), before, "a refusal must not leak a slot");
    }

    // ---- bounded table --------------------------------------------------

    #[test]
    fn a_full_table_still_tracks_a_new_key_by_evicting_a_throwaway_one() {
        let th = Throttle::with_capacity(policy(), 5);
        let now = t0();
        for i in 0..50 {
            th.record_failure(&format!("spray-{i}"), now);
        }
        // The table is saturated with one-failure junk. A real key must still
        // be tracked, or an attacker could stop its failures being counted.
        for _ in 0..3 {
            th.record_failure("real", now);
        }
        assert!(th.retry_after("real", now).is_some(), "the real key must lock");
        assert!(th.buckets.lock().unwrap().len() <= 5);
    }

    #[test]
    fn eviction_never_drops_a_locked_key_or_one_with_an_attempt_in_progress() {
        let th = Throttle::with_capacity(policy(), 3);
        let now = t0();
        for _ in 0..3 {
            th.record_failure("locked", now);
        }
        th.try_reserve("busy", now).unwrap();
        for i in 0..40 {
            th.record_failure(&format!("noise-{i}"), now);
        }
        assert!(th.retry_after("locked", now).is_some());
        assert_eq!(th.in_flight("busy"), 1);
    }

    #[test]
    fn when_nothing_can_be_evicted_a_new_key_is_refused_not_waved_through() {
        let th = Throttle::with_capacity(policy(), 2);
        let now = t0();
        for k in ["a", "b"] {
            for _ in 0..3 {
                th.record_failure(k, now);
            }
        }
        assert!(th.try_reserve("newcomer", now).is_err(), "must fail closed");
        assert!(th.try_reserve("a", now).is_err());
    }

    #[test]
    fn eviction_prefers_keys_with_no_history_of_lockouts() {
        let th = Throttle::with_capacity(policy(), 3);
        let mut now = t0();
        for _ in 0..3 {
            th.record_failure("offender", now);
        }
        now += Duration::from_secs(11); // lockout over, escalation level kept
        th.record_failure("x", now);
        th.record_failure("y", now);
        th.record_failure("z", now); // forces one eviction
        assert!(
            th.buckets.lock().unwrap().contains_key("offender"),
            "a key with a lockout history must outlive one-off keys"
        );
    }

    // ---- global limiter -------------------------------------------------

    #[test]
    fn global_limiter_trips_after_the_limit_and_recovers_after_the_window() {
        let g = GlobalLimiter::new(3, Duration::from_secs(60));
        let now = t0();
        for _ in 0..2 {
            g.record_failure(now);
        }
        assert!(g.retry_after(now).is_none());
        g.record_failure(now);
        let wait = g.retry_after(now + Duration::from_secs(10)).expect("tripped");
        assert_eq!(wait, Duration::from_secs(50));
        assert!(g.retry_after(now + Duration::from_secs(61)).is_none());
    }

    #[test]
    fn global_limiter_with_zero_limit_is_disabled() {
        let g = GlobalLimiter::new(0, Duration::from_secs(60));
        let now = t0();
        for _ in 0..1000 {
            g.record_failure(now);
        }
        assert!(g.retry_after(now).is_none());
    }
}
