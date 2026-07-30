//! In-memory background task registry.
//!
//! Tracks async, fire-and-forget tool invocations (currently only
//! `web_crawl`) so a session can report their progress via `/task` without
//! blocking the turn that started them. Tasks are session-scoped and
//! in-memory only — nothing here is persisted across a process restart,
//! matching the lifetime of other runtime-only session state like `nudges`.

/// Coarse lifecycle status of a background task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundTaskStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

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
    /// Used only by [`crate::session::SessionManager::cancel_background_task`]
    /// to signal the task's background future to stop waiting.
    #[allow(dead_code)]
    pub(crate) cancel_token: tokio_util::sync::CancellationToken,
}

impl BackgroundTaskInfo {
    pub fn new(
        id: String,
        kind: String,
        description: String,
    ) -> (Self, tokio_util::sync::CancellationToken) {
        let cancel_token = tokio_util::sync::CancellationToken::new();
        let info = Self {
            id,
            kind,
            description,
            status: BackgroundTaskStatus::Running,
            started_at: chrono::Utc::now(),
            finished_at: None,
            result_summary: None,
            cancel_token: cancel_token.clone(),
        };
        (info, cancel_token)
    }
}
