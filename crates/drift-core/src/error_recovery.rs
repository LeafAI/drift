//! Autonomous Error Recovery System
//!
//! Implements intelligent error handling with automatic retry strategies, provider fallback,
//! and task restructuring when recovery exhaustion is detected.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;

// ============================================================================
// Error Classification
// ============================================================================

/// Classifies errors into actionable categories for recovery decision-making.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ErrorCategory {
    /// Transient network/service issues: retry with backoff
    /// Examples: timeout, connection reset, 429 rate limit, 503 service unavailable
    Transient,

    /// Permanent logic/configuration errors: don't retry same approach
    /// Examples: invalid auth, malformed input, missing required field
    Permanent,

    /// Provider-specific issue: can fallback to different provider
    /// Examples: provider outage, unsupported feature, quota exhausted
    ProviderSpecific,

    /// Resource exhaustion: back off globally
    /// Examples: token budget exceeded, memory limit, context overflow
    ResourceExhausted,

    /// Task design issue: needs restructuring or user input
    /// Examples: impossible request, conflicting requirements, scope ambiguity
    TaskDesign,

    /// Unknown: treat conservatively (don't retry aggressively)
    Unknown,
}

/// Severity levels drive escalation behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ErrorSeverity {
    /// Can be ignored (warnings, non-critical failures)
    Low,
    /// Should be addressed but doesn't block progress (retry-able errors)
    Medium,
    /// Blocks progress, needs resolution
    High,
    /// Requires immediate escalation and human intervention
    Critical,
}

/// Detailed error classification for automated recovery decision-making.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorClassification {
    /// What kind of error is this?
    pub category: ErrorCategory,

    /// How urgent is it?
    pub severity: ErrorSeverity,

    /// Can we retry the same operation?
    pub retryable: bool,

    /// How many times should we retry?
    pub recommended_retries: u32,

    /// What was the root cause (if known)?
    pub root_cause: Option<String>,

    /// Suggested recovery action
    pub recovery_suggestion: RecoverySuggestion,

    /// Human-readable explanation
    pub explanation: String,
}

/// Guides automated recovery selection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RecoverySuggestion {
    /// Retry with exponential backoff
    RetryWithBackoff { initial_delay_ms: u64, max_delay_ms: u64 },

    /// Try a different provider
    FallbackProvider { reason: String },

    /// Restructure the task (needs user/LLM input)
    RestructureTask { reason: String },

    /// Wait for external condition (e.g., rate limit window)
    WaitForCondition { condition: String, estimated_wait_ms: u64 },

    /// Request user intervention
    EscalateToUser { reason: String },

    /// Continue anyway (non-blocking error)
    Continue { warning: String },
}

// ============================================================================
// Error Recovery State
// ============================================================================

/// Tracks a single recovery attempt.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryAttempt {
    pub timestamp: u64,
    pub attempt_number: u32,
    pub error_category: ErrorCategory,
    pub error_message: String,
    pub action_taken: String,
    pub outcome: RecoveryOutcome,
}

/// Outcome of a recovery attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RecoveryOutcome {
    /// Attempt succeeded, operation completed
    Success,
    /// Attempt failed, will retry
    Failed,
    /// Attempt timed out
    TimedOut,
    /// Attempt was cancelled
    Cancelled,
}

/// Per-operation recovery state machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationRecoveryState {
    pub operation_id: String,
    pub operation_type: String, // e.g., "tool_call", "provider_request", "file_operation"
    pub created_at: u64,
    pub attempts: Vec<RecoveryAttempt>,
    pub current_retry_count: u32,
    pub exhausted: bool,
    pub last_classification: Option<ErrorClassification>,
}

impl OperationRecoveryState {
    pub fn new(operation_id: String, operation_type: String) -> Self {
        Self {
            operation_id,
            operation_type,
            created_at: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            attempts: Vec::new(),
            current_retry_count: 0,
            exhausted: false,
            last_classification: None,
        }
    }

    /// Record a recovery attempt and return whether to continue retrying.
    pub fn record_attempt(&mut self, error: String, classification: ErrorClassification) -> bool {
        if self.exhausted {
            return false;
        }

        let outcome = if classification.retryable && self.current_retry_count < classification.recommended_retries {
            RecoveryOutcome::Failed
        } else {
            RecoveryOutcome::Failed
        };

        self.attempts.push(RecoveryAttempt {
            timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
            attempt_number: self.current_retry_count + 1,
            error_category: classification.category,
            error_message: error,
            action_taken: format!("{:?}", classification.recovery_suggestion),
            outcome,
        });

        self.last_classification = Some(classification.clone());
        self.current_retry_count += 1;

        // Exhaustion logic
        if !classification.retryable || self.current_retry_count >= classification.recommended_retries {
            self.exhausted = true;
            return false;
        }

        true
    }
}

// ============================================================================
// Error Recovery Manager
// ============================================================================

/// Manages error classification and recovery decisions across the session.
#[derive(Debug, Clone)]
pub struct ErrorRecoveryManager {
    operations: HashMap<String, OperationRecoveryState>,
    error_patterns: Vec<ErrorPattern>,
}

/// Learned pattern from historical errors (for future decision-making).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorPattern {
    pub pattern_name: String,
    pub error_category: ErrorCategory,
    pub occurrence_count: u32,
    pub last_seen: u64,
    pub resolved_by: Vec<String>, // List of successful recovery actions
    pub failed_by: Vec<String>,   // List of unsuccessful recovery actions
}

impl ErrorRecoveryManager {
    pub fn new() -> Self {
        Self { operations: HashMap::new(), error_patterns: Vec::new() }
    }

    /// Classify an error for recovery decision-making.
    pub fn classify_error(&self, error_message: &str, context: &ErrorContext) -> ErrorClassification {
        let (category, severity, retryable, recommended_retries) = self.analyze_error(error_message, context);
        let root_cause = self.extract_root_cause(error_message);
        let recovery_suggestion = self.suggest_recovery(&category, &root_cause);
        let explanation = self.explain_error(&category, severity);

        ErrorClassification {
            category,
            severity,
            retryable,
            recommended_retries,
            root_cause,
            recovery_suggestion,
            explanation,
        }
    }

    /// Analyze error message and context to determine classification.
    fn analyze_error(&self, error_message: &str, context: &ErrorContext) -> (ErrorCategory, ErrorSeverity, bool, u32) {
        let lower = error_message.to_lowercase();

        // Network/transient errors
        if lower.contains("timeout") || lower.contains("connection reset") || lower.contains("econnrefused") {
            return (ErrorCategory::Transient, ErrorSeverity::Medium, true, 3);
        }

        // Rate limiting
        if lower.contains("429") || lower.contains("rate limit") || lower.contains("too many requests") {
            return (ErrorCategory::Transient, ErrorSeverity::Medium, true, 5);
        }

        // Service unavailable
        if lower.contains("503") || lower.contains("service unavailable") || lower.contains("temporarily unavailable") {
            return (ErrorCategory::Transient, ErrorSeverity::Medium, true, 3);
        }

        // Context overflow
        if lower.contains("context length") || lower.contains("too many tokens") || lower.contains("context window") {
            return (ErrorCategory::ResourceExhausted, ErrorSeverity::High, false, 0);
        }

        // Auth errors (permanent)
        if lower.contains("unauthorized") || lower.contains("invalid.*key") || lower.contains("authentication failed") {
            return (ErrorCategory::Permanent, ErrorSeverity::High, false, 0);
        }

        // Invalid input (permanent)
        if lower.contains("invalid") || lower.contains("malformed") || lower.contains("bad request") {
            return (ErrorCategory::Permanent, ErrorSeverity::High, false, 0);
        }

        // Provider-specific errors
        if context.provider.is_some() {
            if lower.contains("provider") || lower.contains("api error") || lower.contains("quota exceeded") {
                return (ErrorCategory::ProviderSpecific, ErrorSeverity::High, true, 2);
            }
        }

        // Default: conservative approach
        (ErrorCategory::Unknown, ErrorSeverity::Medium, true, 1)
    }

    /// Extract root cause from error message if possible.
    fn extract_root_cause(&self, error_message: &str) -> Option<String> {
        // Simple heuristics; could be expanded with ML/pattern matching
        if error_message.contains("because") {
            let parts: Vec<&str> = error_message.split("because").collect();
            if parts.len() > 1 {
                return Some(parts[1].trim().to_string());
            }
        }
        None
    }

    /// Suggest recovery action based on error category.
    fn suggest_recovery(&self, category: &ErrorCategory, root_cause: &Option<String>) -> RecoverySuggestion {
        match category {
            ErrorCategory::Transient => RecoverySuggestion::RetryWithBackoff {
                initial_delay_ms: 100,
                max_delay_ms: 5000,
            },
            ErrorCategory::ProviderSpecific => {
                RecoverySuggestion::FallbackProvider { reason: root_cause.as_deref().unwrap_or("provider issue").to_string() }
            }
            ErrorCategory::ResourceExhausted => {
                RecoverySuggestion::WaitForCondition {
                    condition: "resource availability".to_string(),
                    estimated_wait_ms: 60000,
                }
            }
            ErrorCategory::Permanent => {
                RecoverySuggestion::EscalateToUser {
                    reason: root_cause.as_deref().unwrap_or("permanent error").to_string(),
                }
            }
            ErrorCategory::TaskDesign => {
                RecoverySuggestion::RestructureTask {
                    reason: root_cause.as_deref().unwrap_or("task cannot be completed as specified").to_string(),
                }
            }
            ErrorCategory::Unknown => {
                RecoverySuggestion::Continue { warning: "unknown error category".to_string() }
            }
        }
    }

    /// Human-readable error explanation.
    fn explain_error(&self, category: &ErrorCategory, severity: ErrorSeverity) -> String {
        let category_desc = match category {
            ErrorCategory::Transient => "temporary service issue",
            ErrorCategory::Permanent => "permanent configuration or input error",
            ErrorCategory::ProviderSpecific => "provider-specific issue",
            ErrorCategory::ResourceExhausted => "resource exhaustion",
            ErrorCategory::TaskDesign => "task design issue",
            ErrorCategory::Unknown => "unknown error",
        };

        format!("{}; severity: {:?}", category_desc, severity)
    }

    /// Update operation state and return whether to retry.
    pub fn record_error_and_check_retry(
        &mut self,
        operation_id: String,
        operation_type: String,
        error_message: String,
        context: &ErrorContext,
    ) -> (bool, ErrorClassification) {
        let classification = self.classify_error(&error_message, context);
        let should_retry = {
            let state = self.operations.entry(operation_id.clone()).or_insert_with(|| {
                OperationRecoveryState::new(operation_id.clone(), operation_type)
            });
            state.record_attempt(error_message, classification.clone())
        };

        (should_retry, classification)
    }
}

impl Default for ErrorRecoveryManager {
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Error Context (for classification)
// ============================================================================

/// Context for error classification (provider, tool, operation type, etc.)
#[derive(Debug, Clone)]
pub struct ErrorContext {
    pub provider: Option<String>,
    pub tool_name: Option<String>,
    pub operation_type: Option<String>,
    pub current_retry_count: u32,
    pub session_age_secs: u64,
}

impl Default for ErrorContext {
    fn default() -> Self {
        Self {
            provider: None,
            tool_name: None,
            operation_type: None,
            current_retry_count: 0,
            session_age_secs: 0,
        }
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_transient_error() {
        let manager = ErrorRecoveryManager::new();
        let ctx = ErrorContext::default();
        let classification = manager.classify_error("connection timeout after 30s", &ctx);
        assert_eq!(classification.category, ErrorCategory::Transient);
        assert_eq!(classification.severity, ErrorSeverity::Medium);
        assert!(classification.retryable);
        assert_eq!(classification.recommended_retries, 3);
    }

    #[test]
    fn classify_rate_limit_error() {
        let manager = ErrorRecoveryManager::new();
        let ctx = ErrorContext::default();
        let classification = manager.classify_error("HTTP 429: too many requests", &ctx);
        assert_eq!(classification.category, ErrorCategory::Transient);
        assert!(classification.retryable);
        assert_eq!(classification.recommended_retries, 5);
    }

    #[test]
    fn classify_permanent_error() {
        let manager = ErrorRecoveryManager::new();
        let ctx = ErrorContext::default();
        let classification = manager.classify_error("unauthorized: invalid API key", &ctx);
        assert_eq!(classification.category, ErrorCategory::Permanent);
        assert!(!classification.retryable);
    }

    #[test]
    fn classify_resource_exhausted() {
        let manager = ErrorRecoveryManager::new();
        let ctx = ErrorContext::default();
        let classification = manager.classify_error("context length exceeded by 2000 tokens", &ctx);
        assert_eq!(classification.category, ErrorCategory::ResourceExhausted);
        assert!(!classification.retryable);
    }

    #[test]
    fn track_recovery_attempts() {
        let mut state = OperationRecoveryState::new("op1".to_string(), "provider_request".to_string());
        let classification = ErrorClassification {
            category: ErrorCategory::Transient,
            severity: ErrorSeverity::Medium,
            retryable: true,
            recommended_retries: 3,
            root_cause: None,
            recovery_suggestion: RecoverySuggestion::RetryWithBackoff {
                initial_delay_ms: 100,
                max_delay_ms: 1000,
            },
            explanation: "test".to_string(),
        };

        assert!(state.record_attempt("error 1".to_string(), classification.clone()));
        assert!(state.record_attempt("error 2".to_string(), classification.clone()));
        assert!(state.record_attempt("error 3".to_string(), classification.clone()));
        assert!(!state.record_attempt("error 4".to_string(), classification.clone())); // exhausted

        assert_eq!(state.attempts.len(), 4);
        assert!(state.exhausted);
    }
}
