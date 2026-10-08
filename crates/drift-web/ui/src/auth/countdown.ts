/**
 * A wait that counts down to zero, driven by the clock it is given.
 *
 * Pure so the form's "Try again in 12s" behaviour is testable without timers.
 * The remaining time is derived from a deadline (`until`) rather than by
 * decrementing a counter, so a throttled tab that is suspended in the
 * background and woken later shows the real remaining time, not a stale one.
 */

export interface Countdown {
  /** Milliseconds since the epoch at which the wait ends. */
  readonly until: number;
}

export function startCountdown(now: number, seconds: number): Countdown {
  return { until: now + Math.max(0, seconds) * 1000 };
}

/** Whole seconds left, rounded up so "0s" is only ever shown once it is truly over. */
export function secondsLeft(c: Countdown | null, now: number): number {
  if (!c) return 0;
  return Math.max(0, Math.ceil((c.until - now) / 1000));
}

export function isWaiting(c: Countdown | null, now: number): boolean {
  return secondsLeft(c, now) > 0;
}
