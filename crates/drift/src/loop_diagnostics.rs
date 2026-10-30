//! Content-free diagnostics for a tool-loop invocation, including cancelled invocations.

#[derive(Debug, Default)]
pub(crate) struct Counts {
    pub generation_iterations: u64,
    pub inactivity_timeouts: u64,
    pub transient_retries: u64,
    pub rate_limit_retries: u64,
    pub nudge_continuations: u64,
    pub stop_hook_continuations: u64,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

pub(crate) struct LoopDiagnostics {
    session: String,
    started: std::time::Instant,
    pub counts: Counts,
}

impl LoopDiagnostics {
    pub fn new(session: &str) -> Self {
        Self {
            session: session.into(),
            started: std::time::Instant::now(),
            counts: Counts::default(),
        }
    }

    pub fn record_usage(&mut self, usage: Option<&drift_provider::TokenUsage>) {
        if let Some(usage) = usage {
            self.counts.input_tokens = self.counts.input_tokens.saturating_add(usage.input_tokens);
            self.counts.cached_input_tokens =
                self.counts.cached_input_tokens.saturating_add(usage.cache_read_tokens);
            self.counts.output_tokens =
                self.counts.output_tokens.saturating_add(usage.output_tokens);
        }
    }
}

impl Drop for LoopDiagnostics {
    fn drop(&mut self) {
        tracing::info!(
            target: "drift::usage",
            session = %self.session,
            elapsed_ms = self.started.elapsed().as_millis() as u64,
            generation_iterations = self.counts.generation_iterations,
            inactivity_timeouts = self.counts.inactivity_timeouts,
            transient_retries = self.counts.transient_retries,
            rate_limit_retries = self.counts.rate_limit_retries,
            nudge_continuations = self.counts.nudge_continuations,
            stop_hook_continuations = self.counts.stop_hook_continuations,
            input_tokens = self.counts.input_tokens,
            cached_input_tokens = self.counts.cached_input_tokens,
            output_tokens = self.counts.output_tokens,
            "tool loop finished; token totals include completed responses only, generation iterations exclude internal transport and compaction retries"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_usage_is_summed_without_counting_missing_usage_as_known() {
        let mut log = LoopDiagnostics::new("test");
        log.record_usage(None);
        for _ in 0..2 {
            log.record_usage(Some(&drift_provider::TokenUsage {
                input_tokens: 10,
                cache_read_tokens: 20,
                output_tokens: 30,
                cache_creation_tokens: 0,
            }));
        }
        assert_eq!(log.counts.input_tokens, 20);
        assert_eq!(log.counts.cached_input_tokens, 40);
        assert_eq!(log.counts.output_tokens, 60);
        assert_eq!(log.counts.generation_iterations, 0);
    }
}
