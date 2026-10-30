//! Retry mechanism with exponential backoff for robust LLM API calls.

use std::future::Future;
use std::time::Duration;
use tokio::time::sleep;

/// Configuration for retry behavior with exponential backoff.
#[derive(Debug, Clone, Copy)]
pub struct RetryConfig {
    /// Maximum number of retry attempts.
    pub max_retries: u32,
    /// Base delay in milliseconds between retries.
    pub base_delay_ms: u64,
    /// Maximum delay in milliseconds between retries.
    pub max_delay_ms: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self { max_retries: 3, base_delay_ms: 100, max_delay_ms: 5000 }
    }
}

impl RetryConfig {
    /// Creates a new RetryConfig with the specified settings.
    pub fn new(max_retries: u32, base_delay_ms: u64, max_delay_ms: u64) -> Self {
        Self { max_retries, base_delay_ms, max_delay_ms }
    }

    /// Sets the maximum number of retries.
    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Sets the base delay in milliseconds.
    pub fn with_base_delay_ms(mut self, base_delay_ms: u64) -> Self {
        self.base_delay_ms = base_delay_ms;
        self
    }

    /// Sets the maximum delay in milliseconds.
    pub fn with_max_delay_ms(mut self, max_delay_ms: u64) -> Self {
        self.max_delay_ms = max_delay_ms;
        self
    }

    /// Calculates the delay for a given retry attempt using exponential backoff.
    fn calculate_delay(&self, attempt: u32) -> Duration {
        // Saturating arithmetic: a large `attempt` would otherwise overflow
        // `2u64.pow` (panic in debug) or the multiply. The result is clamped to
        // `max_delay_ms` anyway, so saturation is behaviorally identical.
        let delay_ms = self.base_delay_ms.saturating_mul(2u64.saturating_pow(attempt));
        let clamped_delay_ms = delay_ms.min(self.max_delay_ms);
        Duration::from_millis(clamped_delay_ms)
    }
}

/// Executes an asynchronous operation with retry logic using exponential backoff.
///
/// # Arguments
///
/// * `config` - The retry configuration
/// * `f` - A closure that returns a future to execute
///
/// # Returns
///
/// Returns the result of the operation if it succeeds within the retry limit,
/// otherwise returns the last error.
pub async fn with_retry<F, Fut, T, E>(config: &RetryConfig, f: F) -> Result<T, E>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<T, E>>,
    E: std::fmt::Display,
{
    let mut last_error = None;

    for attempt in 0..=config.max_retries {
        match f().await {
            Ok(result) => return Ok(result),
            Err(e) => {
                last_error = Some(e);
                if attempt < config.max_retries {
                    let delay = config.calculate_delay(attempt);
                    sleep(delay).await;
                }
            }
        }
    }

    Err(last_error.expect("max_retries >= 0 ensures at least one attempt"))
}

/// Returns true when `err` is a transient transport-level failure — DNS
/// resolution, TCP connect refused/reset, a timed-out connection, or a
/// request that never made it out (reqwest's `Kind::Request`, which renders
/// as "error sending request for url (...)") — as opposed to an HTTP-level
/// rejection. This legacy policy also retries ambiguous failures after a request may have been
/// accepted upstream. Subscription generation uses the stricter `send_generation_with_retry`
/// instead; a missing response does not establish that a POST was never processed.
fn is_retryable_transport_error(err: &reqwest::Error) -> bool {
    err.is_connect() || err.is_timeout() || err.is_request()
}

/// Sends an HTTP request built by `build_request`, retrying transient
/// transport-level failures (see [`is_retryable_transport_error`]) with
/// exponential backoff before giving up. `build_request` is called again on
/// each attempt so a fresh `RequestBuilder` (and thus a fresh request body)
/// is used every time — `reqwest::RequestBuilder` is consumed by `.send()`
/// and can't be cloned/reused across retries.
///
/// This exists because drift's own Anthropic clients (`anthropic_native`,
/// `anthropic_compat`) call `reqwest` directly rather than going through
/// aisdk, so they don't benefit from aisdk's retry logic and would otherwise
/// fail a whole turn on a single transient network blip.
pub(crate) async fn send_with_retry<F>(
    config: &RetryConfig,
    build_request: F,
) -> Result<reqwest::Response, reqwest::Error>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    send_with_policy(config, build_request, is_retryable_transport_error).await
}

/// Generation POSTs may already be running when a connection resets before headers arrive.
/// Retry only failures known to occur while connecting, not ambiguous post-send failures.
pub(crate) async fn send_generation_with_retry<F>(
    config: &RetryConfig,
    build_request: F,
) -> Result<reqwest::Response, reqwest::Error>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    send_with_policy(config, build_request, reqwest::Error::is_connect).await
}

async fn send_with_policy<F>(
    config: &RetryConfig,
    build_request: F,
    retryable: impl Fn(&reqwest::Error) -> bool,
) -> Result<reqwest::Response, reqwest::Error>
where
    F: Fn() -> reqwest::RequestBuilder,
{
    let mut attempt = 0;
    loop {
        match build_request().send().await {
            Ok(resp) => return Ok(resp),
            Err(e) if retryable(&e) && attempt < config.max_retries => {
                let delay = config.calculate_delay(attempt);
                tracing::warn!(
                    "HTTP request failed with retryable transport error (attempt {}/{}): {e}. \
                     Retrying after {delay:?}...",
                    attempt + 1,
                    config.max_retries + 1,
                );
                attempt += 1;
                sleep(delay).await;
            }
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    #[tokio::test]
    async fn test_retry_success_first_attempt() {
        let config = RetryConfig::default();
        let call_count = Arc::new(AtomicU32::new(0));

        let result: Result<i32, String> = with_retry(&config, || {
            let count = Arc::clone(&call_count);
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(42)
            }
        })
        .await;

        assert_eq!(result.unwrap(), 42);
        assert_eq!(call_count.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn test_retry_eventual_success() {
        let config = RetryConfig::new(3, 1, 10);
        let call_count = Arc::new(AtomicU32::new(0));

        let result: Result<i32, String> = with_retry(&config, || {
            let count = Arc::clone(&call_count);
            async move {
                let current = count.fetch_add(1, Ordering::SeqCst);
                if current < 2 { Err("temporary failure".to_string()) } else { Ok(42) }
            }
        })
        .await;

        assert_eq!(result.unwrap(), 42);
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn test_retry_all_fail() {
        let config = RetryConfig::new(2, 1, 10);
        let call_count = Arc::new(AtomicU32::new(0));

        let result: Result<i32, String> = with_retry(&config, || {
            let count = Arc::clone(&call_count);
            async move {
                count.fetch_add(1, Ordering::SeqCst);
                Err("persistent failure".to_string())
            }
        })
        .await;

        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), "persistent failure");
        assert_eq!(call_count.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn test_retry_config_default() {
        let config = RetryConfig::default();
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.base_delay_ms, 100);
        assert_eq!(config.max_delay_ms, 5000);
    }

    #[test]
    fn test_retry_config_builder() {
        let config = RetryConfig::default()
            .with_max_retries(5)
            .with_base_delay_ms(200)
            .with_max_delay_ms(10000);

        assert_eq!(config.max_retries, 5);
        assert_eq!(config.base_delay_ms, 200);
        assert_eq!(config.max_delay_ms, 10000);
    }

    #[test]
    fn test_calculate_delay_exponential_backoff() {
        let config = RetryConfig::new(3, 100, 5000);

        assert_eq!(config.calculate_delay(0), Duration::from_millis(100));
        assert_eq!(config.calculate_delay(1), Duration::from_millis(200));
        assert_eq!(config.calculate_delay(2), Duration::from_millis(400));
        assert_eq!(config.calculate_delay(3), Duration::from_millis(800));
    }

    #[test]
    fn test_calculate_delay_max_cap() {
        let config = RetryConfig::new(5, 100, 500);

        assert_eq!(config.calculate_delay(0), Duration::from_millis(100));
        assert_eq!(config.calculate_delay(1), Duration::from_millis(200));
        assert_eq!(config.calculate_delay(2), Duration::from_millis(400));
        assert_eq!(config.calculate_delay(3), Duration::from_millis(500));
        assert_eq!(config.calculate_delay(4), Duration::from_millis(500));
    }
}

#[cfg(test)]
mod generation_retry_tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn a_post_accepted_then_reset_is_not_submitted_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        let count = accepted.clone();
        let server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut bytes = [0u8; 4096];
                let _read = stream.read(&mut bytes).await.unwrap();
                // Drop after receiving the request, before sending response headers.
            }
        });
        let client = reqwest::Client::new();
        let result = send_generation_with_retry(&RetryConfig::new(3, 1, 1), || {
            client.post(format!("http://{address}/responses")).body("generation")
        })
        .await;
        assert!(result.is_err());
        assert_eq!(accepted.load(std::sync::atomic::Ordering::SeqCst), 1);
        server.abort();
    }
}
