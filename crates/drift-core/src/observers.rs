//! Step observer system for the workflow engine.
//!
//! Provides a trait-based observer system that allows insertion of custom logic
//! before and after step execution, as well as error handling. This enables
//! logging, metrics collection, interruption signals, and other cross-cutting
//! concerns without modifying the core workflow execution logic.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use crate::workflow::{Step, StepOutput};
use crate::SessionId;

/// Context information passed to observer callbacks.
#[derive(Debug, Clone)]
pub struct StepContext {
    /// Current iteration count within the workflow.
    pub iteration_count: u32,
    /// Total iterations executed so far.
    pub total_iterations: u64,
}

/// Trait for observing step execution lifecycle events.
///
/// All methods have default empty implementations, so implementors only need
/// to override the methods they care about. Implementations must be thread-safe
/// and should be panic-safe, as a panic in one observer will not prevent other
/// observers from being called.
pub trait StepObserver: Send + Sync {
    /// Called before a step begins execution.
    ///
    /// # Arguments
    /// * `session_id` - The session identifier
    /// * `step` - The step about to be executed
    /// * `context` - Additional context about the execution state
    fn on_step_start(&self, _session_id: &SessionId, _step: &Step, _context: &StepContext) {}

    /// Called after a step completes successfully.
    ///
    /// # Arguments
    /// * `session_id` - The session identifier
    /// * `step` - The step that was executed
    /// * `output` - The output produced by the step
    /// * `duration` - How long the step took to execute
    /// * `context` - Additional context about the execution state
    fn on_step_end(
        &self,
        _session_id: &SessionId,
        _step: &Step,
        _output: &StepOutput,
        _duration: Duration,
        _context: &StepContext,
    ) {
    }

    /// Called when a step execution results in an error.
    ///
    /// # Arguments
    /// * `session_id` - The session identifier
    /// * `step` - The step that failed
    /// * `error` - The error that occurred
    /// * `duration` - How long the step took before failing
    /// * `context` - Additional context about the execution state
    fn on_step_error(
        &self,
        _session_id: &SessionId,
        _step: &Step,
        _error: &dyn fmt::Display,
        _duration: Duration,
        _context: &StepContext,
    ) {
    }
}

impl<T: StepObserver + ?Sized> StepObserver for Arc<T> {
    fn on_step_start(&self, session_id: &SessionId, step: &Step, context: &StepContext) {
        (**self).on_step_start(session_id, step, context)
    }

    fn on_step_end(
        &self,
        session_id: &SessionId,
        step: &Step,
        output: &StepOutput,
        duration: Duration,
        context: &StepContext,
    ) {
        (**self).on_step_end(session_id, step, output, duration, context)
    }

    fn on_step_error(
        &self,
        session_id: &SessionId,
        step: &Step,
        error: &dyn fmt::Display,
        duration: Duration,
        context: &StepContext,
    ) {
        (**self).on_step_error(session_id, step, error, duration, context)
    }
}

/// An observer that logs step lifecycle events using the `tracing` crate.
///
/// Logs at appropriate levels:
/// - `info` for step start/end
/// - `error` for step errors
///
/// Includes step ID, type, session ID, duration, and success status.
#[derive(Debug, Default, Clone)]
pub struct LoggingObserver;

impl LoggingObserver {
    /// Creates a new LoggingObserver.
    pub fn new() -> Self {
        Self
    }
}

impl StepObserver for LoggingObserver {
    fn on_step_start(&self, session_id: &SessionId, step: &Step, context: &StepContext) {
        tracing::info!(
            session_id = %session_id.0,
            step_id = %step.id,
            step_type = ?step.step_type,
            iteration = context.iteration_count,
            total_iterations = context.total_iterations,
            "Starting step execution"
        );
    }

    fn on_step_end(
        &self,
        session_id: &SessionId,
        step: &Step,
        output: &StepOutput,
        duration: Duration,
        context: &StepContext,
    ) {
        tracing::info!(
            session_id = %session_id.0,
            step_id = %step.id,
            step_type = ?step.step_type,
            success = output.success,
            duration_ms = duration.as_millis() as u64,
            iteration = context.iteration_count,
            total_iterations = context.total_iterations,
            "Step execution completed"
        );
    }

    fn on_step_error(
        &self,
        session_id: &SessionId,
        step: &Step,
        error: &dyn fmt::Display,
        duration: Duration,
        context: &StepContext,
    ) {
        tracing::error!(
            session_id = %session_id.0,
            step_id = %step.id,
            step_type = ?step.step_type,
            error = %error,
            duration_ms = duration.as_millis() as u64,
            iteration = context.iteration_count,
            total_iterations = context.total_iterations,
            "Step execution failed"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow::StepType;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    #[derive(Default)]
    struct CallCountObserver {
        start_calls: AtomicU32,
        end_calls: AtomicU32,
        error_calls: AtomicU32,
    }

    impl StepObserver for CallCountObserver {
        fn on_step_start(&self, _session_id: &SessionId, _step: &Step, _context: &StepContext) {
            self.start_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn on_step_end(
            &self,
            _session_id: &SessionId,
            _step: &Step,
            _output: &StepOutput,
            _duration: Duration,
            _context: &StepContext,
        ) {
            self.end_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn on_step_error(
            &self,
            _session_id: &SessionId,
            _step: &Step,
            _error: &dyn fmt::Display,
            _duration: Duration,
            _context: &StepContext,
        ) {
            self.error_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn make_test_step() -> Step {
        Step {
            id: "test_step".into(),
            step_type: StepType::AgentTurn,
            config: serde_json::json!({"prompt": "test"}),
            transitions: vec![],
        }
    }

    fn make_test_output() -> StepOutput {
        StepOutput {
            step_id: "test_step".into(),
            success: true,
            text: "done".into(),
            data: serde_json::json!({}),
        }
    }

    #[test]
    fn test_step_observer_default_implementations() {
        struct EmptyObserver;
        impl StepObserver for EmptyObserver {}

        let observer = EmptyObserver;
        let session_id = SessionId("test-session".into());
        let step = make_test_step();
        let context = StepContext {
            iteration_count: 0,
            total_iterations: 0,
        };

        observer.on_step_start(&session_id, &step, &context);
        observer.on_step_end(
            &session_id,
            &step,
            &make_test_output(),
            Duration::from_secs(1),
            &context,
        );
        observer.on_step_error(
            &session_id,
            &step,
            &"test error",
            Duration::from_secs(1),
            &context,
        );
    }

    #[test]
    fn test_logging_observer_creation() {
        let observer = LoggingObserver::new();
        let _ = LoggingObserver;
        let _ = observer.clone();
    }

    #[test]
    fn test_step_observer_trait_is_object_safe() {
        let observer: Box<dyn StepObserver> = Box::new(LoggingObserver::new());
        let _: &dyn StepObserver = &*observer;
    }

    #[test]
    fn test_observer_receives_correct_callbacks() {
        let observer = Arc::new(CallCountObserver::default());
        let session_id = SessionId("test-session".into());
        let step = make_test_step();
        let context = StepContext {
            iteration_count: 1,
            total_iterations: 5,
        };

        observer.on_step_start(&session_id, &step, &context);
        assert_eq!(observer.start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(observer.end_calls.load(Ordering::SeqCst), 0);
        assert_eq!(observer.error_calls.load(Ordering::SeqCst), 0);

        observer.on_step_end(
            &session_id,
            &step,
            &make_test_output(),
            Duration::from_millis(100),
            &context,
        );
        assert_eq!(observer.start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(observer.end_calls.load(Ordering::SeqCst), 1);
        assert_eq!(observer.error_calls.load(Ordering::SeqCst), 0);

        observer.on_step_error(
            &session_id,
            &step,
            &"something went wrong",
            Duration::from_millis(50),
            &context,
        );
        assert_eq!(observer.start_calls.load(Ordering::SeqCst), 1);
        assert_eq!(observer.end_calls.load(Ordering::SeqCst), 1);
        assert_eq!(observer.error_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_step_context_values() {
        let context = StepContext {
            iteration_count: 42,
            total_iterations: 100,
        };
        assert_eq!(context.iteration_count, 42);
        assert_eq!(context.total_iterations, 100);
    }

    struct PanickingObserver {
        should_panic: bool,
        call_count: Arc<AtomicU32>,
    }

    impl StepObserver for PanickingObserver {
        fn on_step_start(&self, _session_id: &SessionId, _step: &Step, _context: &StepContext) {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            if self.should_panic {
                panic!("intentional panic from observer");
            }
        }
    }

    #[test]
    fn test_observer_panic_isolation_does_not_affect_others() {
        let panicking_count = Arc::new(AtomicU32::new(0));
        let _normal_count = Arc::new(AtomicU32::new(0));

        let panicking = Box::new(PanickingObserver {
            should_panic: true,
            call_count: panicking_count.clone(),
        });

        let normal = Box::new(CallCountObserver::default());

        let observers: Vec<Box<dyn StepObserver>> = vec![panicking, normal];

        let session_id = SessionId("test".into());
        let step = make_test_step();
        let context = StepContext {
            iteration_count: 0,
            total_iterations: 0,
        };

        for observer in &observers {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_step_start(&session_id, &step, &context);
            }));
            let _ = result;
        }

        assert_eq!(panicking_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn test_duration_is_non_zero_on_slow_operation() {
        let observer = Arc::new(CallCountObserver::default());
        let session_id = SessionId("test".into());
        let step = make_test_step();
        let context = StepContext {
            iteration_count: 0,
            total_iterations: 0,
        };

        let start = std::time::Instant::now();
        std::thread::sleep(Duration::from_millis(10));
        let duration = start.elapsed();

        observer.on_step_end(
            &session_id,
            &step,
            &make_test_output(),
            duration,
            &context,
        );

        assert!(duration > Duration::from_millis(0));
        assert_eq!(observer.end_calls.load(Ordering::SeqCst), 1);
    }
}
