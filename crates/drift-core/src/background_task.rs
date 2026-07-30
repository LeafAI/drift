//! In-memory background task registry.
//!
//! Tracks async, fire-and-forget tool invocations (currently only
//! `web_crawl`) so a session can report their progress via `/task` without
//! blocking the turn that started them. Tasks are session-scoped and
//! in-memory only — nothing here is persisted across a process restart,
//! matching the lifetime of other runtime-only session state like `nudges`.

use std::sync::{Arc, RwLock};

/// Coarse lifecycle status of a background task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundTaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

/// Shared, last-value-wins live-progress cell for one background task.
///
/// This is the "channel" a running task uses to report intermediate state
/// (e.g. "fetched 3 pages, 12 pending") back to the session without any
/// tokio/mpsc plumbing: the write side is a plain `RwLock::write` call a
/// synchronous tool loop can make directly (safe from a blocking thread),
/// and the read side (`/task`) just takes a snapshot with `RwLock::read`.
/// `None` means the task hasn't reported any progress yet.
pub type ProgressHandle = Arc<RwLock<Option<serde_json::Value>>>;

/// A single background task's tracked state.
#[derive(Debug, Clone)]
pub struct BackgroundTaskInfo {
    /// Session-scoped, monotonic per session (e.g. "task-1", "task-2").
    pub id: String,
    /// Tool kind that spawned this task, e.g. "web_crawl". Any future async
    /// tool can register into the same table under its own kind.
    pub kind: String,
    /// One-line human-readable description, e.g.
    /// "crawling https://docs.example.com/ -> ./scraped-docs".
    pub description: String,
    pub status: BackgroundTaskStatus,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub finished_at: Option<chrono::DateTime<chrono::Utc>>,
    pub result_summary: Option<String>,
    /// Live progress reported by the running task, e.g.
    /// `{"fetched": 12, "pending": 34, "failed": 1, "skipped": 2}`.
    /// Only meaningful while `status == Running`; not cleared on completion
    /// (the final `result_summary` is the source of truth once finished).
    pub progress: ProgressHandle,
    /// Used only by [`crate::session::SessionManager::cancel_background_task`]
    /// to signal the task's background future to stop waiting.
    #[allow(dead_code)]
    pub(crate) cancel_token: tokio_util::sync::CancellationToken,
}

impl BackgroundTaskInfo {
    /// Creates a new task record plus the two handles its caller needs: the
    /// [`tokio_util::sync::CancellationToken`] to later request cancellation,
    /// and the [`ProgressHandle`] to hand to the running task so it can
    /// report live progress. Both handles alias the same state stored on the
    /// returned `Self` (which the caller registers into the session).
    pub fn new(
        id: String,
        kind: String,
        description: String,
    ) -> (Self, tokio_util::sync::CancellationToken, ProgressHandle) {
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let progress: ProgressHandle = Arc::new(RwLock::new(None));
        let info = Self {
            id,
            kind,
            description,
            status: BackgroundTaskStatus::Running,
            started_at: chrono::Utc::now(),
            finished_at: None,
            result_summary: None,
            progress: Arc::clone(&progress),
            cancel_token: cancel_token.clone(),
        };
        (info, cancel_token, progress)
    }
}
