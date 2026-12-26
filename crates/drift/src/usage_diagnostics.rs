use drift_provider::{DriftProviderResult, GenerateResponse};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

static NEXT_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// One logical provider invocation, not each transport retry or an entire turn.
pub(crate) struct GenerationDiagnostic {
    request_id: u64,
    started: Instant,
    finished: AtomicBool,
}

impl GenerationDiagnostic {
    pub(crate) fn start(session_id: &str) -> Self {
        let diagnostic = Self {
            request_id: NEXT_REQUEST_ID.fetch_add(1, Ordering::Relaxed),
            started: Instant::now(),
            finished: AtomicBool::new(false),
        };
        tracing::info!(
            target: "drift::usage_diagnostics",
            request_id = diagnostic.request_id,
            session_id,
            attempted_calls = 1u64,
            "provider_generation_started"
        );
        diagnostic
    }

    pub(crate) fn span(&self) -> tracing::Span {
        tracing::info_span!(
            target: "drift::usage_diagnostics",
            "provider_generation",
            request_id = self.request_id
        )
    }

    pub(crate) fn finish(self, result: &DriftProviderResult<GenerateResponse>) {
        self.finished.store(true, Ordering::Relaxed);
        let (usage, stop_reason, model) = match result {
            Ok(response) => (response.usage.as_ref(), None, response.model_used.as_deref()),
            Err(drift_provider::DriftProviderError::ProviderRefusal { usage, model }) => {
                (usage.as_ref(), Some("refusal"), model.as_deref())
            }
            Err(drift_provider::DriftProviderError::MaxTokensNoOutput { usage, model, .. }) => {
                (usage.as_ref(), Some("max_tokens"), model.as_deref())
            }
            Err(_) => (None, None, None),
        };
        tracing::info!(
            target: "drift::usage_diagnostics",
            request_id = self.request_id,
            elapsed_ms = self.started.elapsed().as_millis() as u64,
            outcome = if result.is_ok() { "success" } else { "error" },
            stop_reason = stop_reason,
            model = model,
            usage_available = usage.is_some(),
            input_tokens = usage.map(|u| u.input_tokens),
            cache_read_tokens = usage.map(|u| u.cache_read_tokens),
            cache_creation_tokens = usage.map(|u| u.cache_creation_tokens),
            output_tokens = usage.map(|u| u.output_tokens),
            "provider_generation_finished"
        );
    }
}

impl Drop for GenerationDiagnostic {
    fn drop(&mut self) {
        if !self.finished.load(Ordering::Relaxed) {
            tracing::info!(
                target: "drift::usage_diagnostics",
                request_id = self.request_id,
                elapsed_ms = self.started.elapsed().as_millis() as u64,
                outcome = "dropped",
                usage_available = false,
                "provider_generation_finished"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct Writer(Arc<Mutex<Vec<u8>>>);

    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn capture(action: impl FnOnce()) -> String {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let writer = Writer(bytes.clone());
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, action);
        String::from_utf8(bytes.lock().unwrap().clone()).unwrap()
    }

    fn response(usage: Option<drift_provider::TokenUsage>) -> GenerateResponse {
        GenerateResponse {
            provider_replay: None,
            text: "PRIVATE_RESPONSE".into(),
            reasoning_content: Some("PRIVATE_REASONING".into()),
            tool_calls: vec![],
            tool_results: vec![],
            is_finished: true,
            truncated: false,
            usage,
            model_used: None,
        }
    }

    #[test]
    fn reports_one_attempt_and_usage_without_response_content() {
        let log = capture(|| {
            GenerationDiagnostic::start("session-test").finish(&Ok(response(Some(
                drift_provider::TokenUsage {
                    input_tokens: 40,
                    cache_read_tokens: 60,
                    cache_creation_tokens: 3,
                    output_tokens: 30,
                },
            ))));
        });
        assert_eq!(log.matches("provider_generation_started").count(), 1);
        assert_eq!(log.matches("provider_generation_finished").count(), 1);
        for field in [
            "attempted_calls=1",
            "elapsed_ms=",
            "outcome=\"success\"",
            "input_tokens=40",
            "cache_read_tokens=60",
            "cache_creation_tokens=3",
            "output_tokens=30",
            "usage_available=true",
        ] {
            assert!(log.contains(field), "missing {field}: {log}");
        }
        assert!(!log.contains("PRIVATE"));
    }

    #[test]
    fn provider_span_correlates_nested_usage_events() {
        let log = capture(|| {
            let diagnostic = GenerationDiagnostic::start("s");
            diagnostic.span().in_scope(|| {
                tracing::info!(target: "drift::usage_diagnostics", "mock_completed_usage");
            });
            diagnostic.finish(&Ok(response(None)));
        });
        let nested = log.lines().find(|line| line.contains("mock_completed_usage")).unwrap();
        assert!(nested.contains("provider_generation{request_id="), "{log}");
    }

    #[test]
    fn missing_usage_is_not_reported_as_zero() {
        let log = capture(|| GenerationDiagnostic::start("s").finish(&Ok(response(None))));
        assert!(log.contains("usage_available=false"));
        assert!(!log.contains("input_tokens="));
    }

    #[test]
    fn refusal_diagnostics_report_reason_model_and_usage() {
        let log = capture(|| {
            GenerationDiagnostic::start("s").finish(&Err(
                drift_provider::DriftProviderError::ProviderRefusal {
                    model: Some("mock-model".into()),
                    usage: Some(drift_provider::TokenUsage {
                        input_tokens: 55,
                        ..Default::default()
                    }),
                },
            ))
        });
        for field in [
            "outcome=\"error\"",
            "stop_reason=\"refusal\"",
            "model=\"mock-model\"",
            "input_tokens=55",
            "output_tokens=0",
        ] {
            assert!(log.contains(field), "missing {field}: {log}");
        }
    }

    #[test]
    fn errors_do_not_log_sensitive_error_messages() {
        let log = capture(|| {
            GenerationDiagnostic::start("s").finish(&Err(
                drift_provider::DriftProviderError::InitializationError("PRIVATE_ERROR".into()),
            ))
        });
        assert!(log.contains("outcome=\"error\""));
        assert!(!log.contains("PRIVATE_ERROR"));
        assert_eq!(log.matches("provider_generation_finished").count(), 1);
    }

    #[test]
    fn dropped_invocation_reports_unknown_usage_once() {
        let log = capture(|| drop(GenerationDiagnostic::start("s")));
        assert!(log.contains("outcome=\"dropped\""));
        assert!(log.contains("usage_available=false"));
        assert_eq!(log.matches("provider_generation_finished").count(), 1);
    }
}
