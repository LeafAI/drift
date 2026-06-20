//! Rate limiting using token bucket algorithm for LLM API rate control.

use std::sync::Mutex;
use std::time::Instant;
use thiserror::Error;

/// Error type for rate limiting operations.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum RateLimitError {
    /// Rate limit exceeded - too many requests.
    #[error("rate limit exceeded: {0}")]
    Exceeded(String),
}

/// A token bucket rate limiter.
///
/// Controls the rate of requests by maintaining a bucket of tokens.
/// Each request consumes one token, and tokens are refilled at a
/// constant rate over time.
#[derive(Debug)]
pub struct RateLimiter {
    state: Mutex<RateLimiterState>,
}

#[derive(Debug)]
struct RateLimiterState {
    tokens: u32,
    max_tokens: u32,
    window_secs: u64,
    last_refill: Instant,
}

impl RateLimiter {
    /// Creates a new RateLimiter with the specified capacity.
    ///
    /// # Arguments
    ///
    /// * `max_requests` - Maximum number of requests allowed per window
    /// * `window_secs` - Time window in seconds
    ///
    /// # Examples
    ///
    /// ```
    /// use drift_provider::rate_limiter::RateLimiter;
    ///
    /// // Allow 10 requests per 60 seconds
    /// let limiter = RateLimiter::new(10, 60);
    /// ```
    pub fn new(max_requests: u32, window_secs: u64) -> Self {
        Self {
            state: Mutex::new(RateLimiterState {
                tokens: max_requests,
                max_tokens: max_requests,
                window_secs,
                last_refill: Instant::now(),
            }),
        }
    }

    /// Attempts to acquire a token for making a request.
    ///
    /// Returns `Ok(())` if a token is available, otherwise returns
    /// `Err(RateLimitError::Exceeded)`.
    ///
    /// Tokens are automatically refilled based on elapsed time.
    pub fn acquire(&self) -> Result<(), RateLimitError> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| RateLimitError::Exceeded("rate limiter mutex poisoned".to_string()))?;

        self.refill_tokens(&mut state);

        if state.tokens > 0 {
            state.tokens -= 1;
            Ok(())
        } else {
            Err(RateLimitError::Exceeded(format!(
                "rate limit of {} requests per {} seconds exceeded",
                state.max_tokens, state.window_secs
            )))
        }
    }

    /// Refills tokens based on elapsed time since last refill.
    fn refill_tokens(&self, state: &mut RateLimiterState) {
        let now = Instant::now();
        let elapsed = now.duration_since(state.last_refill);
        let elapsed_secs = elapsed.as_secs();

        if elapsed_secs > 0 {
            let refill_rate = state.max_tokens as f64 / state.window_secs as f64;
            let tokens_to_add = (refill_rate * elapsed_secs as f64).floor() as u32;

            if tokens_to_add > 0 {
                state.tokens = state.tokens.saturating_add(tokens_to_add);
                state.tokens = state.tokens.min(state.max_tokens);
                state.last_refill = now;
            }
        }
    }

    /// Returns the current number of available tokens.
    ///
    /// This is primarily for testing and debugging.
    pub fn available_tokens(&self) -> u32 {
        let mut state = self.state.lock().expect("rate limiter mutex poisoned");
        self.refill_tokens(&mut state);
        state.tokens
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_rate_limiter_acquire() {
        let limiter = RateLimiter::new(5, 60);

        for _ in 0..5 {
            assert!(limiter.acquire().is_ok());
        }
    }

    #[test]
    fn test_rate_limiter_exceeded() {
        let limiter = RateLimiter::new(2, 60);

        assert!(limiter.acquire().is_ok());
        assert!(limiter.acquire().is_ok());

        let result = limiter.acquire();
        assert!(result.is_err());
        assert!(matches!(result.unwrap_err(), RateLimitError::Exceeded(_)));
    }

    #[test]
    fn test_rate_limiter_refill() {
        let limiter = RateLimiter::new(10, 1);

        for _ in 0..10 {
            assert!(limiter.acquire().is_ok());
        }
        assert!(limiter.acquire().is_err());

        std::thread::sleep(Duration::from_millis(1500));

        assert!(limiter.acquire().is_ok());
        assert!(limiter.acquire().is_ok());
    }

    #[test]
    fn test_rate_limiter_new() {
        let limiter = RateLimiter::new(10, 60);
        assert_eq!(limiter.available_tokens(), 10);
    }

    #[test]
    fn test_rate_limiter_partial_refill() {
        let limiter = RateLimiter::new(10, 10);

        for _ in 0..10 {
            assert!(limiter.acquire().is_ok());
        }
        assert_eq!(limiter.available_tokens(), 0);

        std::thread::sleep(Duration::from_millis(5500));

        let available = limiter.available_tokens();
        assert!((4..=6).contains(&available));
    }

    #[test]
    fn test_rate_limiter_max_cap() {
        let limiter = RateLimiter::new(5, 1);

        std::thread::sleep(Duration::from_millis(2000));

        assert_eq!(limiter.available_tokens(), 5);
    }

    #[test]
    fn test_rate_limit_error_display() {
        let error = RateLimitError::Exceeded("test message".to_string());
        assert!(error.to_string().contains("test message"));
    }
}
