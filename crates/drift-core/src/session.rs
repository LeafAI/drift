#[cfg(test)]
use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::messages::Message;
#[cfg(test)]
use aisdk::core::messages::{AssistantMessage, SystemMessage, UserMessage};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::info;

use crate::background_task::{BackgroundTaskInfo, BackgroundTaskStatus};
use crate::delegation::DelegationInfo;
use crate::history::{HistoryPage, HistoryRange};
use crate::persistence::{
    ProviderIoEvent, SessionListEntry, SessionMetadata, SessionStatus, SessionStore,
    TrajectoryEvent,
};
use crate::workflow::WorkflowDefinition;
use crate::{CoreError, SessionId};

/// Per-session running token totals. `cache_hit_tokens` mirrors
/// `cache_read_tokens` (the spec's named summary). `total_tokens` sums each
/// turn's billable total = cache_read + cache_creation + output.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_hit_tokens: u64,
    pub total_tokens: u64,
}

/// A one-line preview of a single message, returned by
/// [`SessionManager::recent_previews`]. `index` is the absolute 0-based
/// position in the session's message vector (the address `/mark`/`/unmark`
/// consume); `preview` is truncated to 64 characters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessagePreview {
    pub index: usize,
    pub role: String,
    pub preview: String,
    pub compactable: bool,
    pub timestamp: chrono::DateTime<chrono::Utc>,
}

/// Returns `(role_label, text)` for a message, used to build previews. Tool
/// calls and tool results render as short bracketed descriptors since they
/// carry no user-facing prose.
pub fn preview_of(msg: &Message) -> (String, String) {
    use aisdk::core::language_model::LanguageModelResponseContentType as C;
    match msg {
        Message::System(s) => ("system".to_string(), s.content.clone()),
        Message::User(u) => ("user".to_string(), u.content.clone()),
        Message::Developer(d) => ("developer".to_string(), d.clone()),
        Message::Tool(t) => ("tool".to_string(), format!("[tool result: {}]", t.tool.name)),
        Message::Assistant(a) => {
            let text = match &a.content {
                C::Text(t) => t.clone(),
                C::Reasoning { content, .. } => content.clone(),
                C::ToolCall(tc) => format!("[tool call: {}]", tc.tool.name),
                C::ReasonedResponse { text, tool_calls, .. } => {
                    if !text.is_empty() {
                        text.clone()
                    } else if let Some(tc) = tool_calls.first() {
                        format!("[tool call: {}]", tc.tool.name)
                    } else {
                        String::new()
                    }
                }
                C::NotSupported(s) => s.clone(),
            };
            ("assistant".to_string(), text)
        }
    }
}

/// Generates a readable `%Y%m%d%H%M%S` session ID, appending `-N` when more
/// than one session is created within the same second so IDs stay unique
/// within the process (collisions would otherwise clobber the session map and
/// share a persistence directory).
fn next_session_id(now: &chrono::DateTime<chrono::Local>) -> String {
    use std::sync::{Mutex, OnceLock};
    static LAST: OnceLock<Mutex<(String, u32)>> = OnceLock::new();

    let base = now.format("%Y%m%d%H%M%S").to_string();
    let mut guard = LAST.get_or_init(|| Mutex::new((String::new(), 0))).lock().unwrap();
    if guard.0 == base {
        guard.1 += 1;
        format!("{base}-{}", guard.1)
    } else {
        *guard = (base.clone(), 0);
        base
    }
}

/// [`next_session_id`] for every process that keeps its sessions under `base_dir`: two that make
/// a session in the same second would otherwise give both the same id, and one set of files. The
/// last id given is in a locked file there. `None` if that file cannot be used.
fn shared_session_id(
    base_dir: &std::path::Path,
    now: impl FnOnce() -> chrono::DateTime<chrono::Local>,
) -> Option<String> {
    use std::io::{Read, Seek, Write};
    let dir = base_dir.join("sessions");
    std::fs::create_dir_all(&dir).ok()?;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(".last-id"))
        .ok()?;
    file.lock().ok()?;
    let mut last = String::new();
    file.read_to_string(&mut last).ok()?;
    // Read under the lock, so that a later id is never for an earlier second.
    let second = now().format("%Y%m%d%H%M%S").to_string();
    let id = match last.trim().split_once('-') {
        Some((s, n)) if s == second => format!("{second}-{}", n.parse::<u32>().ok()? + 1),
        None if last.trim() == second => format!("{second}-1"),
        _ => second,
    };
    file.set_len(0).ok()?;
    file.rewind().ok()?;
    file.write_all(id.as_bytes()).ok()?;
    Some(id)
}

/// Condition guarding a session's auto-nudge. New variants extend the set of
/// recognized `/nudge` conditions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NudgeCondition {
    /// The plan still has open (non-closed) items.
    PlanNotEmpty,
    /// The provider rejected the last request with HTTP 429 (rate limited).
    RateLimited,
    /// Like `PlanNotEmpty`, but fires at most once per turn regardless of how
    /// many consecutive no-tool-call responses occur, rather than repeating
    /// on every stall. Disabled by default: unlike `PlanNotEmpty` (which
    /// repeats every stall once configured), this is the one-shot "maybe the
    /// model just lost track of its plan" nudge -- opt-in via
    /// `/nudge plan-not-empty-once <prompt>` so it never fires unless a user
    /// explicitly wants it.
    PlanNotEmptyOnce,
}

/// Per-session auto-nudge setting, configured via `/nudge`. When the model
/// ends a turn without tool calls and `condition` holds, `prompt` is sent
/// back to it and the turn continues. Absent (disabled) by default: drift
/// cannot tell a model that lost track of its plan from one legitimately
/// waiting on the user (e.g. a confirmation), so re-prompting is opt-in.
/// The conditions are independent: a session may hold one config per
/// condition at the same time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NudgeConfig {
    pub condition: NudgeCondition,
    pub prompt: String,
    /// `/nudge plan-not-empty:<sec>` only: while the plan has open items, a
    /// generation that returns nothing within this window is cancelled and
    /// replaced by a fresh query carrying `prompt`. `None` (no timeout) for
    /// the suffix-less form and always `None` for [`NudgeCondition::RateLimited`].
    pub timeout_secs: Option<u64>,
}

/// The `kind` a scheduled wakeup registers its background task under.
pub const SCHEDULE_WAKEUP_KIND: &str = "schedule_wakeup";

/// What is running in a [`SessionManager`], as counted by [`SessionManager::running_work`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RunningWork {
    /// Background tasks (`web_crawl`, ...) and delegations that have not finished.
    pub background_tasks: u32,
    /// Scheduled wakeups that have not fired (or, if recurring, not been cancelled).
    pub pending_wakeups: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: SessionId,
    pub name: String,
    pub created_at: u64,
    pub workflow: Option<WorkflowDefinition>,
    #[serde(default)]
    pub config: HashMap<String, String>,
    #[serde(skip)]
    pub messages: Vec<Message>,
    /// Per-message "may be summarized by `/compact`" flag, lockstep with
    /// `messages`. `true` by default; `/mark` sets it to `false`.
    #[serde(skip)]
    pub compactable: Vec<bool>,
    /// Per-message creation time (UTC), lockstep with `messages`. Used by
    /// `/recent` to anchor a view at a historical timestamp.
    #[serde(skip)]
    pub message_times: Vec<chrono::DateTime<chrono::Utc>>,
    #[serde(skip)]
    store: Option<Arc<SessionStore>>,
    /// The session that spawned this one through `delegate`; `None` for a
    /// top-level session. A delegation's lifetime is not tied to any client.
    #[serde(skip)]
    pub parent_id: Option<SessionId>,
    /// Running token usage totals for the session.
    #[serde(default)]
    pub token_usage: SessionTokenUsage,
    /// Context-window occupancy as of the most recently completed turn
    /// (`input + cache_read + cache_creation + output` for that turn).
    /// Overwritten (not accumulated) each turn by [`SessionManager::add_token_usage`].
    /// Used by the proactive auto-compact threshold check. `0` until the
    /// first turn completes.
    #[serde(default)]
    pub last_context_tokens: u64,
    #[serde(skip)]
    pub plan: Vec<crate::plan::PlanItem>,
    /// The working directory this session's tool calls operate relative to
    /// (read by `SessionContext.cwd` at every tool call -- see drift's
    /// `AcpServer::make_session_context`). Set exactly once, from the ACP
    /// `session/new` request's own `cwd` field, at session creation --
    /// see [`SessionManager::set_session_cwd`]'s doc for why `session/load`
    /// and `session/resume` must never change it afterward: this session's
    /// on-disk storage path is derived from the *creation-time* project
    /// directory, so relocating `cwd` later would silently desync the
    /// session from the directory its history actually belongs to. `None`
    /// means "not yet set" (a session created before this field existed, or
    /// a workflow/test session that never went through `session/new`) --
    /// callers fall back to the process-wide `std::env::current_dir()`.
    #[serde(skip)]
    pub cwd: Option<PathBuf>,
    /// Auto-nudge settings for this session, at most one per condition
    /// (runtime-only, empty = disabled).
    #[serde(skip)]
    pub nudges: Vec<NudgeConfig>,
    /// Per-message fingerprints of the most recent request logged to `io.jsonl`,
    /// used to log only the tail appended since the previous request. Runtime
    /// only; a resumed process starts empty and re-logs the first request in
    /// full.
    #[serde(skip)]
    io_logged_fingerprints: Vec<u64>,
}

impl Session {
    pub fn new(name: String) -> Self {
        // Human-readable, sortable session IDs: local-time `%Y%m%d%H%M%S`.
        // The ID and `created_at` are derived from the same instant.
        let now = chrono::Local::now();
        let id = SessionId(next_session_id(&now));
        let created_at = now.timestamp().max(0) as u64;

        Self {
            id,
            name,
            created_at,
            workflow: None,
            config: HashMap::new(),
            messages: Vec::new(),
            compactable: Vec::new(),
            message_times: Vec::new(),
            store: None,
            parent_id: None,
            token_usage: SessionTokenUsage::default(),
            last_context_tokens: 0,
            plan: Vec::new(),
            cwd: None,
            nudges: Vec::new(),
            io_logged_fingerprints: Vec::new(),
        }
    }

    pub fn with_id(id: String, name: String) -> Self {
        let created_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        Self {
            id: SessionId(id),
            name,
            created_at,
            workflow: None,
            config: HashMap::new(),
            messages: Vec::new(),
            compactable: Vec::new(),
            message_times: Vec::new(),
            store: None,
            parent_id: None,
            token_usage: SessionTokenUsage::default(),
            last_context_tokens: 0,
            plan: Vec::new(),
            cwd: None,
            nudges: Vec::new(),
            io_logged_fingerprints: Vec::new(),
        }
    }

    pub fn with_workflow(mut self, workflow: WorkflowDefinition) -> Self {
        self.workflow = Some(workflow);
        self
    }
}

/// What [`SessionManager::load_session`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadOutcome {
    /// The session was in memory already.
    AlreadyLoaded,
    /// This call read the session from disk.
    Restored,
    /// There is no such session, in memory or on disk.
    NotFound,
}

/// A session without its history: see [`SessionManager::session_brief`].
#[derive(Debug, Clone)]
pub struct SessionBrief {
    pub name: String,
    pub created_at: u64,
    pub cwd: Option<PathBuf>,
    pub workflow: Option<WorkflowDefinition>,
    /// The session that spawned this one through `delegate`, if any.
    pub parent_id: Option<SessionId>,
    pub token_usage: SessionTokenUsage,
    pub last_context_tokens: u64,
    pub message_count: usize,
    /// When the most recent user message was added.
    pub last_user_message_at: Option<chrono::DateTime<chrono::Utc>>,
    /// When the most recent message of any kind was added.
    pub last_activity_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Configuration for persistent sessions.
#[derive(Debug, Clone)]
pub struct PersistenceConfig {
    pub base_dir: PathBuf,
    pub project_name: String,
}

/// Stable fingerprint of one serialized request message, used to find the
/// common prefix between consecutive requests for incremental `io.jsonl`
/// logging. Hashes the JSON string form since `serde_json::Value` is not
/// itself `Hash`.
fn fingerprint_message(v: &serde_json::Value) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    serde_json::to_string(v).unwrap_or_default().hash(&mut hasher);
    hasher.finish()
}

/// Whose a saved session is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavedOwner {
    /// There is no saved session of that id.
    Unsaved,
    /// Saved without an owner: made before owners were recorded, or without a web user.
    Nobody,
    User(String),
}

pub struct SessionManager {
    sessions: Arc<RwLock<HashMap<SessionId, Session>>>,
    persistence: Option<PersistenceConfig>,
    /// Runtime-only background task table, one list per session, oldest
    /// first. Not persisted — same lifetime as `nudges`.
    background_tasks: Arc<RwLock<HashMap<SessionId, Vec<BackgroundTaskInfo>>>>,
    /// Monotonic per-session task id counter, keyed by session so ids read
    /// as "task-1", "task-2", ... within a session regardless of how many
    /// other sessions exist.
    background_task_counters: Arc<RwLock<HashMap<SessionId, u64>>>,
    /// Runtime-only delegation table, one list per parent session, oldest
    /// first. Not persisted -- unlike the delegation's own *sub-session*
    /// (which is fully persisted to disk, per the `delegate` tool's design),
    /// this index of "which delegations does this parent session have" is
    /// rebuilt fresh each process start, same lifetime as `background_tasks`.
    delegations: Arc<RwLock<HashMap<SessionId, Vec<DelegationInfo>>>>,
    /// Monotonic per-parent-session delegation id counter ("1", "2", ...).
    delegation_counters: Arc<RwLock<HashMap<SessionId, u64>>>,
    /// Per-session turn mutex. The ACP request handler holds this for the
    /// full duration of a `session/prompt` turn (or workflow run), and
    /// `compact_once` also holds it for its snapshot-summarize-writeback
    /// sequence, so at most one turn -- and at most one compaction -- ever
    /// runs per session at a time.
    ///
    /// Without this, two sources of concurrency corrupt session state:
    /// - Two full turns racing the same session (an overlapping/retried
    ///   `session/prompt`, or a `schedule_wakeup` firing mid-turn) each read
    ///   and append to the same message history independently, interleaving
    ///   their writes into what is effectively a forked, incoherent
    ///   conversation.
    /// - Two compactions racing the same session (e.g. a proactive check on
    ///   one turn-loop iteration overlapping another from a second
    ///   concurrent turn) each read the same stale snapshot, summarize
    ///   independently, and their writebacks stomp on each other -- observed
    ///   as repeated "[context compacted]" notices with the message count
    ///   growing instead of shrinking.
    ///
    /// A new `session/prompt` for a session with an already-running turn
    /// preempts it (cancels the old turn, then waits for this lock) rather
    /// than queuing or rejecting -- see `handle_prompt_request`. Created
    /// lazily per session, never removed (a session's lock is cheap to keep
    /// for its lifetime).
    turn_locks: Arc<RwLock<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>>,
    /// Per-session disk-persistence mutex, serializing this session's own
    /// blocking file writes (`save_messages`, `append_event`,
    /// `write_metadata`, ...) so two concurrent writers can't interleave
    /// their `File::create`/`rename` calls into a corrupt or out-of-order
    /// result. Deliberately a *different* lock from `turn_locks`: unlike a
    /// full turn, a single persistence call is meant to be quick and must
    /// never be held across LLM round-trips, so a slash command or
    /// background task's small write is never forced to wait for an
    /// in-flight turn's *entire* duration -- only for whichever other write
    /// to the same session's files happens to be in flight right now.
    /// Created lazily per session, never removed, same lifetime rationale
    /// as `turn_locks`.
    persist_locks: Arc<RwLock<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>>,
    /// Runtime-only report batches, shared by clones. Registration is synchronous so a
    /// spawned waiter cannot miss a report merely because its task has not been polled.
    pending_followups: Arc<std::sync::Mutex<std::collections::HashSet<SessionId>>>,
    /// The tool list of each session with `tools.mode: compact`. Runtime-only: a restarted process
    /// makes a new one.
    tool_catalogs: Arc<std::sync::Mutex<HashMap<SessionId, ToolCatalog>>>,
    /// See [`crate::session_env`]. Runtime-only.
    envs: Arc<crate::session_env::SessionEnvs>,
}

/// What a session's model was shown of its tools, fixed when the session first asked it.
#[derive(Debug, Clone, Default)]
pub struct ToolCatalog {
    /// The tools in the model's list.
    pub shown: BTreeSet<String>,
    /// The tools that are reached through `use_tool`.
    pub known: BTreeSet<String>,
    /// Those of `known` the model has not been told about.
    pub added: BTreeSet<String>,
    /// The description of `use_tool`.
    pub description: String,
}

impl SessionManager {
    fn catalogs(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, ToolCatalog>> {
        self.tool_catalogs.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The variables `giver`, a connection, gave the session. They replace any it had.
    pub fn set_session_env(&self, id: &SessionId, giver: u64, env: Vec<(String, String)>) {
        self.envs.set(id, giver, env);
    }

    pub fn session_env(&self, id: &SessionId) -> crate::SessionEnv {
        self.envs.get(id)
    }

    /// Forgets what a connection gave, when it closes.
    pub fn drop_env_given_by(&self, giver: u64) {
        self.envs.remove_given_by(giver);
    }

    pub fn tool_catalog(&self, id: &SessionId) -> Option<ToolCatalog> {
        self.catalogs().get(id).cloned()
    }

    /// Sets the session's catalog, or with `None` forgets it, so that the next one is made anew.
    pub fn set_tool_catalog(&self, id: &SessionId, catalog: Option<ToolCatalog>) {
        let mut catalogs = self.catalogs();
        match catalog {
            Some(catalog) => catalogs.insert(id.clone(), catalog),
            None => catalogs.remove(id),
        };
    }

    /// The tools the model has not been told about; they count as told from now on.
    pub fn take_added_tools(&self, id: &SessionId) -> BTreeSet<String> {
        self.catalogs().get_mut(id).map(|c| std::mem::take(&mut c.added)).unwrap_or_default()
    }

    /// Marks a report batch before spawning its follow-up task.
    /// Call only after the report is appended to history. A snapshot that lands between the
    /// append and this call leaves one redundant follow-up (bounded, one generation); marking
    /// earlier would instead let that snapshot clear the marker without seeing the report and
    /// lose the follow-up, which is worse.
    pub fn mark_pending_followup(&self, session_id: &SessionId) {
        let mut pending = self.pending_followups.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("recovering poisoned pending follow-up registry");
            poisoned.into_inner()
        });
        pending.insert(session_id.clone());
    }

    /// Claims all reports registered so far. Call only while holding this session's turn guard.
    /// Reports registered after this claim form the next batch, even while a turn is running.
    pub fn take_pending_followup(&self, session_id: &SessionId) -> bool {
        let mut pending = self.pending_followups.lock().unwrap_or_else(|poisoned| {
            tracing::warn!("recovering poisoned pending follow-up registry");
            poisoned.into_inner()
        });
        pending.remove(session_id)
    }

    /// Whether a report was added that no model input has contained yet.
    pub fn has_pending_followup(&self, session_id: &SessionId) -> bool {
        self.pending_followups
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains(session_id)
    }

    /// Takes model input and consumes the pending batch under one read lock, so a report is
    /// either in this snapshot (marker cleared) or appended later (marker kept).
    pub async fn messages_for_generation(&self, id: &SessionId) -> Result<Vec<Message>, CoreError> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
        self.take_pending_followup(id);
        Ok(session.messages.clone())
    }

    pub fn new() -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            persistence: None,
            background_tasks: Arc::new(RwLock::new(HashMap::new())),
            background_task_counters: Arc::new(RwLock::new(HashMap::new())),
            delegations: Arc::new(RwLock::new(HashMap::new())),
            delegation_counters: Arc::new(RwLock::new(HashMap::new())),
            turn_locks: Arc::new(RwLock::new(HashMap::new())),
            persist_locks: Arc::new(RwLock::new(HashMap::new())),
            pending_followups: Arc::default(),
            tool_catalogs: Arc::default(),
            envs: Arc::default(),
        }
    }

    /// Returns the root persistence directory (e.g. `~/.drift`), if configured.
    pub fn persistence_base_dir(&self) -> Option<&std::path::Path> {
        self.persistence.as_ref().map(|c| c.base_dir.as_path())
    }

    pub fn with_persistence(base_dir: PathBuf, project_name: String) -> Self {
        Self {
            sessions: Arc::new(RwLock::new(HashMap::new())),
            persistence: Some(PersistenceConfig { base_dir, project_name }),
            background_tasks: Arc::new(RwLock::new(HashMap::new())),
            background_task_counters: Arc::new(RwLock::new(HashMap::new())),
            delegations: Arc::new(RwLock::new(HashMap::new())),
            delegation_counters: Arc::new(RwLock::new(HashMap::new())),
            turn_locks: Arc::new(RwLock::new(HashMap::new())),
            persist_locks: Arc::new(RwLock::new(HashMap::new())),
            pending_followups: Arc::default(),
            tool_catalogs: Arc::default(),
            envs: Arc::default(),
        }
    }

    /// Sets up on-disk persistence for a brand-new `session`, storing it
    /// under this manager's own `project_name` -- the directory `drift`
    /// (or `drift chat`) happened to be launched from/`--cwd`'d to at
    /// process start.
    ///
    /// This is correct for every caller EXCEPT session creation through the
    /// ACP `session/new` request, which carries its own, potentially
    /// different, `cwd` -- see [`Self::setup_persistence_for_cwd`] for that
    /// case, and its doc for why the distinction matters.
    fn setup_persistence(&self, session: &mut Session) {
        let Some(config) = &self.persistence else { return };
        self.setup_persistence_under_project(session, &config.base_dir, &config.project_name);
    }

    /// Like [`Self::setup_persistence`], but stores `session` under the
    /// project folder derived from `cwd` (via
    /// [`crate::persistence::project_name_for_cwd`]) instead of this
    /// manager's own launch-time `project_name`.
    ///
    /// This is what `handle_new_session` (ACP `session/new`) must call: a
    /// client can request a session for any working directory, and that
    /// session's on-disk home should be the project folder matching ITS OWN
    /// cwd, not whichever directory the long-lived `drift acp --listen`
    /// process happened to be started from. Before this existed, a
    /// session's cwd (the ACP request's own `cwd` field) was recorded in
    /// its `metadata.json` for tool execution and `/metadata` purposes, but
    /// its actual storage path was always the SERVING PROCESS's own
    /// project directory -- so `drift acp` running with cwd `a/`, asked to
    /// create a session for cwd `a/b/`, would silently store that session
    /// under `a/`'s project folder instead of `a/b/`'s. A later attempt to
    /// resume that session from a process whose own cwd genuinely is
    /// `a/b/` (the directory a user would naturally expect the session to
    /// live under) would then fail to find it under its own project,
    /// forcing a fall-through disk-wide search (see
    /// [`Self::restore_session`]) to locate it.
    ///
    /// No-op (leaves `session.store` as `None`) when this manager itself
    /// has no persistence configured -- unchanged from `setup_persistence`.
    fn setup_persistence_for_cwd(&self, session: &mut Session, cwd: &std::path::Path) {
        let Some(config) = &self.persistence else { return };
        let project_name = crate::persistence::project_name_for_cwd(cwd);
        self.setup_persistence_under_project(session, &config.base_dir, &project_name);
    }

    /// Shared tail of [`Self::setup_persistence`]/[`Self::setup_persistence_for_cwd`]:
    /// creates the on-disk store under `base_dir/sessions/project_name/<id>/`
    /// and writes its initial metadata.
    fn setup_persistence_under_project(
        &self,
        session: &mut Session,
        base_dir: &std::path::Path,
        project_name: &str,
    ) {
        if let Ok(store) = SessionStore::new(base_dir, project_name, &session.id.0) {
            let now = chrono::Utc::now().to_rfc3339();
            let _ = store.init_metadata(&SessionMetadata {
                id: session.id.0.clone(),
                name: session.name.clone(),
                created_at: now,
                model: None,
                status: SessionStatus::Active,
                project_name: project_name.to_string(),
                mode: None,
                config: HashMap::new(),
                cwd: session.cwd.as_ref().map(|p| p.to_string_lossy().into_owned()),
                project_id: None,
                owner: None,
            });
            session.store = Some(Arc::new(store));
        }
    }

    /// A session with an id that no other process has been given.
    fn new_session(&self, name: String) -> Session {
        let mut session = Session::new(name);
        if let Some(id) = self
            .persistence
            .as_ref()
            .and_then(|config| shared_session_id(&config.base_dir, chrono::Local::now))
        {
            session.id = SessionId(id);
        }
        session
    }

    pub async fn create_session(&self, name: String) -> Session {
        let mut session = self.new_session(name);
        self.setup_persistence(&mut session);

        let id = session.id.clone();
        info!("Creating session: {} ({})", session.name, id.0);

        let mut sessions = self.sessions.write().await;
        sessions.insert(id, session.clone());
        session
    }

    /// Like [`Self::create_session`], but for the ACP `session/new` path:
    /// stores the session under the project folder derived from `cwd`
    /// (see [`Self::setup_persistence_for_cwd`]'s doc) and records `cwd` as
    /// the session's own working directory from the start, rather than the
    /// two-step "create under the process's own project, then
    /// `set_session_cwd` to patch metadata afterward" this replaces --
    /// that old sequence never moved (or even chose correctly) the
    /// session's actual storage location, only its recorded metadata
    /// field, which is the root cause `setup_persistence_for_cwd` fixes.
    pub async fn create_session_for_cwd(&self, name: String, cwd: std::path::PathBuf) -> Session {
        let mut session = self.new_session(name);
        session.cwd = Some(cwd.clone());
        self.setup_persistence_for_cwd(&mut session, &cwd);

        let id = session.id.clone();
        info!("Creating session: {} ({}) for cwd {:?}", session.name, id.0, cwd);

        let mut sessions = self.sessions.write().await;
        sessions.insert(id, session.clone());
        session
    }

    /// [`Self::create_session_for_cwd`]'s workflow-carrying counterpart,
    /// mirroring [`Self::create_session_with_workflow`].
    pub async fn create_session_with_workflow_for_cwd(
        &self,
        name: String,
        workflow: WorkflowDefinition,
        cwd: std::path::PathBuf,
    ) -> Session {
        let mut session = self.new_session(name).with_workflow(workflow);
        session.cwd = Some(cwd.clone());
        self.setup_persistence_for_cwd(&mut session, &cwd);

        let id = session.id.clone();
        info!("Creating session with loop: {} ({}) for cwd {:?}", session.name, id.0, cwd);

        let mut sessions = self.sessions.write().await;
        sessions.insert(id, session.clone());
        session
    }

    /// Creates a session under a caller-chosen id.
    ///
    /// A session already in memory under `id` is returned as it is, never
    /// replaced: callers reach this after finding the id neither in memory nor
    /// on disk, and another task may have restored it in between. Replacing it
    /// would swap the restored history for an empty one, and the next append
    /// would then overwrite the saved history too.
    pub async fn create_session_with_id(&self, id: &str, name: String) -> Session {
        self.insert_new_session(Session::with_id(id.to_string(), name)).await
    }

    /// Shared tail of the create-under-an-id constructors: sets up storage and
    /// inserts `session` unless its id is already taken.
    async fn insert_new_session(&self, mut session: Session) -> Session {
        // The guard a restore of this id holds from start to finish: once it is ours, a
        // restore that was under way has put its session in memory, and no other can begin
        // before the new session's files are written.
        let persist_guard = self.persist_guard(&session.id).await;
        let _held = persist_guard.lock().await;
        if let Some(existing) = self.sessions.read().await.get(&session.id) {
            return existing.clone();
        }
        self.setup_persistence(&mut session);
        info!("Creating session with ID: {} ({})", session.name, session.id.0);

        let mut sessions = self.sessions.write().await;
        sessions.entry(session.id.clone()).or_insert(session).clone()
    }

    /// Creates a persisted sub-session for the `delegate` tool, stored
    /// nested under its PARENT session's own directory --
    /// `<parent_session_dir>/delegations/<id>/` -- rather than as a sibling
    /// of every other top-level session in the project. This makes a
    /// delegation genuinely belong to the specific session that spawned it
    /// (found, deleted, and cleaned up alongside it), instead of being
    /// scattered flat across the whole project where an unrelated session
    /// happens to live.
    ///
    /// `parent_id` must already exist in this manager (it's read to find
    /// the parent's own on-disk directory via its `SessionStore`). Falls
    /// back to an in-memory-only sub-session when either this manager has
    /// no persistence configured at all, or the parent session itself has
    /// no persisted store (e.g. it was created under
    /// `--no-session-persistence`, or simply doesn't exist) -- a delegation
    /// cannot gain persistence its own parent doesn't have.
    pub async fn create_delegation_session(
        &self,
        parent_id: &SessionId,
        id: &str,
        name: String,
    ) -> Session {
        let mut session = Session::with_id(id.to_string(), name);
        // Set before the session is published, so no listing can see it unmarked.
        session.parent_id = Some(parent_id.clone());
        self.envs.inherit(parent_id, &session.id);

        let parent_owner = self
            .session_store(parent_id)
            .await
            .and_then(|store| store.load_metadata().ok().and_then(|metadata| metadata.owner));
        let parent_session_dir = {
            let sessions = self.sessions.read().await;
            sessions
                .get(parent_id)
                .and_then(|s| s.store.as_ref())
                .map(|s| s.session_dir().to_path_buf())
        };
        if let Some(parent_session_dir) = parent_session_dir
            && let Ok(store) = SessionStore::new_nested_under(&parent_session_dir, &session.id.0)
        {
            let now = chrono::Utc::now().to_rfc3339();
            let _ = store.init_metadata(&SessionMetadata {
                id: session.id.0.clone(),
                name: session.name.clone(),
                created_at: now,
                model: None,
                status: SessionStatus::Active,
                project_name: format!("{}/delegations", parent_id.0),
                owner: parent_owner,
                mode: None,
                config: HashMap::new(),
                cwd: session.cwd.as_ref().map(|p| p.to_string_lossy().into_owned()),
                project_id: None,
            });
            session.store = Some(Arc::new(store));
        }

        let sid = session.id.clone();
        info!(
            "Creating delegation sub-session: {} ({}) under parent {}",
            session.name, sid.0, parent_id.0
        );

        let mut sessions = self.sessions.write().await;
        sessions.insert(sid, session.clone());
        session
    }

    pub async fn create_session_with_workflow(
        &self,
        name: String,
        workflow: WorkflowDefinition,
    ) -> Session {
        let mut session = self.new_session(name).with_workflow(workflow);
        self.setup_persistence(&mut session);

        let id = session.id.clone();
        info!("Creating session with loop: {} ({})", session.name, id.0);

        let mut sessions = self.sessions.write().await;
        sessions.insert(id, session.clone());
        session
    }

    pub async fn create_session_with_id_and_workflow(
        &self,
        id: &str,
        name: String,
        workflow: WorkflowDefinition,
    ) -> Session {
        self.insert_new_session(Session::with_id(id.to_string(), name).with_workflow(workflow))
            .await
    }

    pub async fn get_session(&self, id: &SessionId) -> Result<Session, CoreError> {
        let sessions = self.sessions.read().await;
        sessions.get(id).cloned().ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))
    }

    /// IDs of the in-memory sessions that are `delegate` sub-sessions.
    pub async fn delegation_session_ids(&self) -> std::collections::HashSet<SessionId> {
        let sessions = self.sessions.read().await;
        sessions.values().filter(|s| s.parent_id.is_some()).map(|s| s.id.clone()).collect()
    }

    pub async fn list_sessions(&self) -> Vec<Session> {
        let sessions = self.sessions.read().await;
        sessions.values().cloned().collect()
    }

    /// Lightweight summaries of sessions currently in memory, including
    /// sessions without persistence. Do not clone message bodies just to list
    /// the sessions. The metadata is synthesized, never written to disk.
    pub async fn list_active_session_entries(&self) -> Vec<SessionListEntry> {
        let sessions = self.sessions.read().await;
        sessions
            .values()
            .map(|session| {
                let created_at = chrono::DateTime::from_timestamp(session.created_at as i64, 0)
                    .map(|dt| dt.to_rfc3339())
                    .unwrap_or_default();
                let last_user_message_at = session
                    .messages
                    .iter()
                    .zip(session.message_times.iter())
                    .rev()
                    .find(|(m, _)| matches!(m, Message::User(_)))
                    .map(|(_, ts)| *ts);
                SessionListEntry {
                    metadata: SessionMetadata {
                        id: session.id.0.clone(),
                        name: session.name.clone(),
                        created_at,
                        model: None,
                        status: SessionStatus::Active,
                        project_name: String::new(),
                        mode: None,
                        config: HashMap::new(),
                        cwd: session.cwd.as_ref().map(|p| p.to_string_lossy().into_owned()),
                        project_id: None,
                        owner: None,
                    },
                    last_activity_at: session.message_times.last().copied(),
                    message_count: session.messages.len(),
                    last_user_message_at,
                }
            })
            .collect()
    }

    /// Everything about a session except its history.
    ///
    /// [`Self::get_session`] copies every message; code that only wants the
    /// working directory or the token totals, and runs once per tool call or
    /// per streamed chunk, must use this instead.
    pub async fn session_brief(&self, id: &SessionId) -> Result<SessionBrief, CoreError> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
        let last_user_message_at = session
            .messages
            .iter()
            .zip(session.message_times.iter())
            .rev()
            .find(|(m, _)| matches!(m, Message::User(_)))
            .map(|(_, ts)| *ts);
        Ok(SessionBrief {
            name: session.name.clone(),
            created_at: session.created_at,
            cwd: session.cwd.clone(),
            workflow: session.workflow.clone(),
            parent_id: session.parent_id.clone(),
            token_usage: session.token_usage.clone(),
            last_context_tokens: session.last_context_tokens,
            message_count: session.messages.len(),
            last_user_message_at,
            last_activity_at: session.message_times.last().copied(),
        })
    }

    /// One page of `id`'s history: up to `limit` messages from `range`
    /// (`usize::MAX` takes them all), never split inside a tool call.
    ///
    /// Only the page is copied. A [`HistoryRange::Before`] cursor whose message
    /// is no longer in the history (compaction folded it away) is
    /// [`CoreError::HistoryCursorNotFound`]; the caller starts again from the
    /// newest page.
    pub async fn history_page(
        &self,
        id: &SessionId,
        range: HistoryRange<'_>,
        limit: usize,
    ) -> Result<HistoryPage, CoreError> {
        use crate::history::{cursor_at, locate, window, window_after, window_reaching};
        let sessions = self.sessions.read().await;
        let session = sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
        let (messages, times) = (&session.messages, &session.message_times);
        let window = match range {
            HistoryRange::Newest => window(messages, times, messages.len(), limit),
            HistoryRange::Before(cursor) => {
                let end =
                    locate(messages, times, cursor).ok_or(CoreError::HistoryCursorNotFound)?;
                window(messages, times, end, limit)
            }
            HistoryRange::NewestSince(cursor) => match locate(messages, times, cursor) {
                Some(reach) => window_reaching(messages, times, limit, reach),
                None => window(messages, times, messages.len(), limit),
            },
            HistoryRange::After(cursor) => locate(messages, times, cursor)
                .and_then(|known| window_after(messages, times, known, limit))
                .ok_or(CoreError::HistoryCursorNotFound)?,
        };
        Ok(HistoryPage {
            messages: messages[window.start..window.end].to_vec(),
            times: times.get(window.start..window.end).unwrap_or_default().to_vec(),
            window,
            end: cursor_at(messages, times, messages.len().wrapping_sub(1)),
            total: messages.len(),
        })
    }

    /// Names the newest message of `id`. `None` without a session or a message.
    pub async fn history_end(&self, id: &SessionId) -> Option<crate::history::HistoryCursor> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(id)?;
        let last = session.messages.len().checked_sub(1)?;
        crate::history::cursor_at(&session.messages, &session.message_times, last)
    }

    /// Removes a session from the IN-MEMORY map only. Errors if the session
    /// isn't currently in memory. Does **not** touch anything on disk --
    /// used for ephemeral sessions that were never meant to be persisted at
    /// all (e.g. a workflow's scratch sub-session), not for permanently
    /// deleting a session a user asked to remove. See
    /// [`delete_persisted_session`](Self::delete_persisted_session) for that.
    pub async fn delete_session(&self, id: &SessionId) -> Result<(), CoreError> {
        self.set_tool_catalog(id, None);
        self.envs.remove(id);
        let mut sessions = self.sessions.write().await;
        sessions
            .remove(id)
            .map(|_| {
                info!("Deleted session: {}", id.0);
            })
            .ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))
    }

    /// Permanently deletes a session: removes it from the in-memory map (if
    /// present -- unlike [`delete_session`](Self::delete_session), it is
    /// not an error for the session to be absent from memory, since
    /// `session/delete` is expected to work on a session known only via
    /// `session/list`, which reads straight from disk without loading
    /// sessions into memory) and removes its entire on-disk directory
    /// (`~/.drift/sessions/<project>/<id>/` -- metadata, messages,
    /// trajectory, plan, io log, everything). This is what actually
    /// distinguishes it from [`close_session`](Self::close_session), which
    /// deliberately leaves the session restorable on disk.
    ///
    /// Returns `Err(CoreError::SessionNotFound)` if the session exists in
    /// neither memory nor on disk (persistence not configured also counts
    /// as "not found" here, since there is nothing to have deleted). The
    /// directory is only ever removed if it is confirmed to exist first --
    /// this deliberately avoids `SessionStore::new`'s side effect of
    /// `create_dir_all`ing a session directory that doesn't exist yet,
    /// which would otherwise let a delete of a nonexistent id silently
    /// fabricate an empty directory instead of erroring.
    ///
    /// Checks this manager's own project first, then -- like
    /// [`Self::restore_session`] -- falls back to searching every project
    /// folder under `base_dir/sessions/`: a session created for a
    /// different cwd (see `create_session_for_cwd`'s doc) lives under a
    /// project folder this manager's own `project_name` may not match, and
    /// `session/delete` (typically driven by a `session/list` result that
    /// already spans every project) must still be able to remove it.
    pub async fn delete_persisted_session(&self, id: &SessionId) -> Result<(), CoreError> {
        let in_memory = self.sessions.write().await.remove(id).is_some();

        let on_disk = if let Some(config) = self.persistence.as_ref() {
            let primary_dir =
                config.base_dir.join("sessions").join(&config.project_name).join(&id.0);
            let session_dir = if primary_dir.exists() {
                Some(primary_dir)
            } else {
                Self::find_session_store_in_any_project(&config.base_dir, &id.0)
                    .map(|store| store.session_dir().to_path_buf())
            };
            match session_dir {
                Some(session_dir) => {
                    std::fs::remove_dir_all(&session_dir).map_err(|e| {
                        CoreError::MemoryError(format!(
                            "Failed to delete session directory {:?}: {}",
                            session_dir, e
                        ))
                    })?;
                    true
                }
                None => false,
            }
        } else {
            false
        };

        if !in_memory && !on_disk {
            return Err(CoreError::SessionNotFound(id.0.clone()));
        }
        info!("Permanently deleted session: {} (in_memory={in_memory}, on_disk={on_disk})", id.0);
        Ok(())
    }

    pub async fn session_store(
        &self,
        id: &SessionId,
    ) -> Option<std::sync::Arc<crate::persistence::SessionStore>> {
        let sessions = self.sessions.read().await;
        sessions.get(id).and_then(|s| s.store.clone())
    }

    /// Records whose session it is, in memory only when it is not saved.
    pub async fn set_session_owner(&self, id: &SessionId, owner: &str) {
        let Some(store) = self.session_store(id).await else { return };
        let owner = owner.to_string();
        let written = Self::persist_blocking(move || {
            let metadata = store.load_metadata()?;
            store.write_metadata(&SessionMetadata { owner: Some(owner), ..metadata })
        })
        .await;
        if let Err(e) = written {
            tracing::warn!("Failed to record the owner of session {}: {e}", id.0);
        }
    }

    /// Who the saved session `id` belongs to. A delegation belongs to whom its parent does.
    pub fn saved_owner(&self, id: &str) -> SavedOwner {
        let Some(config) = &self.persistence else { return SavedOwner::Unsaved };
        if id.contains(['/', '\\']) || id.contains("..") {
            return SavedOwner::Unsaved;
        }
        let load = |id: &str| {
            let primary = SessionStore::open(&config.base_dir, &config.project_name, id);
            primary.load_metadata().ok().or_else(|| {
                Self::find_session_store_in_any_project(&config.base_dir, id)?.load_metadata().ok()
            })
        };
        let metadata = load(id).or_else(|| load(id.rsplit_once('-')?.0));
        match metadata {
            None => SavedOwner::Unsaved,
            Some(SessionMetadata { owner: None, .. }) => SavedOwner::Nobody,
            Some(SessionMetadata { owner: Some(owner), .. }) => SavedOwner::User(owner),
        }
    }

    pub async fn session_exists(&self, id: &SessionId) -> bool {
        let sessions = self.sessions.read().await;
        sessions.contains_key(id)
    }

    pub async fn session_count(&self) -> usize {
        let sessions = self.sessions.read().await;
        sessions.len()
    }

    /// Adds a message to the session's in-memory conversation history and
    /// persists the updated history to disk immediately (when persistence is
    /// configured). The new message is compactable by default and stamped
    /// with the current UTC time.
    ///
    /// Persisting on every call rather than once at end-of-turn (the
    /// previous behavior, via a separate `save_messages` call in the ACP
    /// handler) means a mid-turn crash — a killed process, panic, or a tool
    /// like `shell_exec` corrupting drift's own stdio — loses at most the
    /// single message that was never added, never a whole turn's worth of
    /// assistant/tool_call/tool_result history. A turn that produces N
    /// messages does N small atomic writes instead of one at the end; for
    /// the message volumes and turn lengths this handles that overhead is
    /// negligible next to the LLM round-trip it's paired with, and each write
    /// is still atomic (temp file + rename) so a crash mid-write can't
    /// corrupt `messages.json` itself, only leave it one message stale.
    pub async fn add_message(&self, id: &SessionId, message: Message) -> Result<(), CoreError> {
        self.add_messages(id, vec![message]).await
    }

    /// Adds a batch of messages atomically: all of `messages` are appended
    /// under a single write-lock acquisition and persisted in one
    /// `save_messages` call, so no other writer (a concurrent background-task
    /// completion, another turn) can observe or insert a message in between
    /// any two of them. Use this instead of multiple sequential
    /// [`add_message`](Self::add_message) calls whenever the messages must
    /// stay contiguous — e.g. an assistant tool-call message immediately
    /// followed by its tool-result message, which some providers (DeepSeek,
    /// other OpenAI-compatible APIs) require to be strictly adjacent.
    pub async fn add_messages(
        &self,
        id: &SessionId,
        messages: Vec<Message>,
    ) -> Result<(), CoreError> {
        self.append_messages(id, messages, false).await
    }

    /// Appends a background report and marks it pending in one step, under the same lock a
    /// generation snapshot takes. A turn therefore either sees the report and consumes the
    /// marker, or does not see it and leaves the marker for the follow-up.
    pub async fn add_background_report(
        &self,
        id: &SessionId,
        message: Message,
    ) -> Result<(), CoreError> {
        self.append_messages(id, vec![message], true).await
    }

    async fn append_messages(
        &self,
        id: &SessionId,
        messages: Vec<Message>,
        mark_followup: bool,
    ) -> Result<(), CoreError> {
        if messages.is_empty() {
            return Ok(());
        }
        // Held across both the in-memory mutation and the disk write below
        // (not just the write itself) so two concurrent appends for this session can never
        // persist their snapshots out of order -- see `persist_guard`'s and `persist_blocking`'s
        // docs.
        let persist_guard = self.persist_guard(id).await;
        let _held = persist_guard.lock().await;

        let snapshot = {
            let mut sessions = self.sessions.write().await;
            let session =
                sessions.get_mut(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            let now = chrono::Utc::now();
            for message in messages {
                session.messages.push(message);
                session.compactable.push(true);
                session.message_times.push(now);
            }
            if mark_followup {
                self.mark_pending_followup(id);
            }
            session.store.clone().map(|store| {
                (
                    store,
                    session.messages.clone(),
                    session.compactable.clone(),
                    session.message_times.clone(),
                )
            })
        };
        // The in-memory append above is already visible to every other caller; persisting it
        // happens after `self.sessions` is released (and off the async runtime thread) -- see
        // `persist_blocking`'s doc for why.
        if let Some((store, messages, compactable, times)) = snapshot {
            Self::persist_blocking(move || store.save_messages(&messages, &compactable, &times))
                .await?;
        }
        Ok(())
    }

    /// Replaces a session's entire in-memory message history. Used by reactive
    /// context compaction to swap the original messages for a compacted set
    /// (head + summary + recent tail). Errors if the session does not exist.
    /// All replacement messages become compactable and are stamped `now`;
    /// callers needing to preserve flags/timestamps use
    /// [`replace_messages_with_meta`](Self::replace_messages_with_meta).
    pub async fn replace_messages(
        &self,
        id: &SessionId,
        messages: Vec<Message>,
    ) -> Result<(), CoreError> {
        let now = chrono::Utc::now();
        let compactable = vec![true; messages.len()];
        let times = vec![now; messages.len()];
        self.replace_messages_with_meta(id, messages, compactable, times).await
    }

    /// Replaces a session's message history along with its per-message
    /// compactable flags and timestamps. Panics if the three vectors are not
    /// the same length (a programming error — they are always built lockstep).
    ///
    /// This is an unconditional overwrite: it discards whatever is currently
    /// in `session.messages` in favor of `messages`. Safe only when the
    /// caller holds a lock (or otherwise guarantees) that nothing else can
    /// have appended to the session between the caller's read and this
    /// write. Compaction does *not* use this directly for that reason -- see
    /// [`apply_compaction`](Self::apply_compaction), which detects and
    /// preserves concurrent appends instead of silently dropping them.
    pub async fn replace_messages_with_meta(
        &self,
        id: &SessionId,
        messages: Vec<Message>,
        compactable: Vec<bool>,
        times: Vec<chrono::DateTime<chrono::Utc>>,
    ) -> Result<(), CoreError> {
        assert_eq!(messages.len(), compactable.len(), "messages/compactable length mismatch");
        assert_eq!(messages.len(), times.len(), "messages/times length mismatch");
        let mut sessions = self.sessions.write().await;
        let session =
            sessions.get_mut(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
        session.messages = messages;
        session.compactable = compactable;
        session.message_times = times;
        Ok(())
    }

    /// Applies a compaction result computed from a message-history snapshot
    /// of length `snapshot_len`, safely reconciling against whatever the
    /// session's *current* history looks like rather than blindly
    /// overwriting it.
    ///
    /// `compact_once`'s summarization call to the LLM can take seconds; if
    /// anything else appended messages to this session while it was running
    /// (a concurrent `web_crawl` completion, a retried/overlapping
    /// `session/prompt`, another nudge), an unconditional overwrite based on
    /// the pre-summarization snapshot would silently discard every message
    /// appended since -- and if two compactions race the same way, each
    /// stomping on the other's result, the net effect is the message count
    /// growing instead of shrinking with a fresh "\[context compacted\]"
    /// notice every time, never actually converging.
    ///
    /// Instead: if the session's current message count still equals
    /// `snapshot_len`, nothing was appended concurrently and `messages` is
    /// used as-is (the common, fast path). If the count has grown to `n >
    /// snapshot_len`, every message from index `snapshot_len..n` -- newer
    /// than anything the compaction plan saw -- is preserved by appending it
    /// (compactable, timestamped `now`) after `messages`. If the session's
    /// current count is *less* than `snapshot_len` (another compaction won
    /// the race and already shrank history while this one was summarizing),
    /// this call is abandoned entirely (returns `Ok(false)`) rather than
    /// re-introducing the very duplication a second overwrite would cause;
    /// the caller's compaction is treated as redundant work whose result is
    /// simply dropped.
    ///
    /// Returns `Ok(true)` when the compaction was applied, `Ok(false)` when
    /// it was abandoned because a concurrent compaction already ran.
    pub async fn apply_compaction(
        &self,
        id: &SessionId,
        snapshot_len: usize,
        messages: Vec<Message>,
        compactable: Vec<bool>,
    ) -> Result<bool, CoreError> {
        assert_eq!(messages.len(), compactable.len(), "messages/compactable length mismatch");

        // See `add_messages` for why the persist guard spans both the
        // in-memory mutation and the disk write.
        let persist_guard = self.persist_guard(id).await;
        let _held = persist_guard.lock().await;

        let snapshot = {
            let mut sessions = self.sessions.write().await;
            let session =
                sessions.get_mut(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;

            let current_len = session.messages.len();
            if current_len < snapshot_len {
                // A concurrent compaction already shrank history below what
                // this one planned against; applying this stale plan on top
                // would re-duplicate work that's already done. Drop it.
                return Ok(false);
            }

            let now = chrono::Utc::now();
            let mut new_messages = messages;
            let mut new_compactable = compactable;
            // Preserve anything appended after the snapshot this plan was
            // built from -- it's strictly newer than everything the plan
            // accounted for, so it belongs after the plan's own tail.
            for i in snapshot_len..current_len {
                new_messages.push(session.messages[i].clone());
                new_compactable.push(session.compactable.get(i).copied().unwrap_or(true));
            }
            let new_times = vec![now; new_messages.len()];

            session.messages = new_messages;
            session.compactable = new_compactable;
            session.message_times = new_times;
            session.store.clone().map(|store| {
                (
                    store,
                    session.messages.clone(),
                    session.compactable.clone(),
                    session.message_times.clone(),
                )
            })
        };
        if let Some((store, messages, compactable, times)) = snapshot {
            Self::persist_blocking(move || store.save_messages(&messages, &compactable, &times))
                .await?;
        }
        Ok(true)
    }

    /// Number of messages currently in the session's history.
    pub async fn message_count(&self, id: &SessionId) -> Result<usize, CoreError> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
        Ok(session.messages.len())
    }

    /// Sets the compactable flag for the message at `index`. Errors with
    /// [`CoreError::MessageIndexOutOfRange`] when `index` is past the end.
    pub async fn set_message_compactable(
        &self,
        id: &SessionId,
        index: usize,
        compactable: bool,
    ) -> Result<(), CoreError> {
        let mut sessions = self.sessions.write().await;
        let session =
            sessions.get_mut(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
        let slot =
            session.compactable.get_mut(index).ok_or(CoreError::MessageIndexOutOfRange(index))?;
        *slot = compactable;
        Ok(())
    }

    /// Returns the session's per-message compactable flags, lockstep with the
    /// message history. Used by `compact_once` to protect marked messages.
    pub async fn get_compactable_flags(&self, id: &SessionId) -> Result<Vec<bool>, CoreError> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
        Ok(session.compactable.clone())
    }

    /// Returns previews of recent messages. When `before` is `Some(t)`, only
    /// messages whose timestamp is `<= t` are considered; then the last `n` of
    /// that (chronological) set are returned, each carrying its absolute index,
    /// role label, a 64-char preview, its compactable flag, and its timestamp.
    pub async fn recent_previews(
        &self,
        id: &SessionId,
        n: usize,
        before: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<Vec<MessagePreview>, CoreError> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;

        let mut selected: Vec<MessagePreview> = session
            .messages
            .iter()
            .enumerate()
            .filter(|(i, _)| match before {
                Some(t) => session.message_times.get(*i).map(|ts| *ts <= t).unwrap_or(true),
                None => true,
            })
            .map(|(i, msg)| {
                let (role, text) = preview_of(msg);
                let preview: String = text.chars().take(64).collect();
                MessagePreview {
                    index: i,
                    role,
                    preview,
                    compactable: session.compactable.get(i).copied().unwrap_or(true),
                    timestamp: session
                        .message_times
                        .get(i)
                        .copied()
                        .unwrap_or_else(chrono::Utc::now),
                }
            })
            .collect();

        if selected.len() > n {
            selected = selected.split_off(selected.len() - n);
        }
        Ok(selected)
    }

    /// Accumulate one turn's token usage into the session's running totals.
    /// No-op if the session does not exist. `total_tokens` grows by the
    /// billable turn total (cache_read + cache_creation + output).
    pub async fn add_token_usage(
        &self,
        id: &SessionId,
        input: u64,
        output: u64,
        cache_read: u64,
        cache_creation: u64,
    ) {
        let mut sessions = self.sessions.write().await;
        if let Some(session) = sessions.get_mut(id) {
            let u = &mut session.token_usage;
            u.input_tokens += input;
            u.output_tokens += output;
            u.cache_read_tokens += cache_read;
            u.cache_creation_tokens += cache_creation;
            u.cache_hit_tokens += cache_read;
            u.total_tokens += cache_read + cache_creation + output;
            session.last_context_tokens = input + cache_read + cache_creation + output;
        }
    }

    /// Returns all messages in the session.
    pub async fn get_messages(&self, id: &SessionId) -> Result<Vec<Message>, CoreError> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
        Ok(session.messages.clone())
    }

    /// Replaces `id`'s active system prompt with `new_prompt`, for
    /// mid-session agent switching (`/agent:<plugin>:<agent>` and the
    /// `agent` tool). Replaces every leading [`Message::System`] entry
    /// (there is normally exactly one) with a single new one; the rest of
    /// the history (and its compactable flags/timestamps) is left
    /// untouched, so the switch does not discard conversation context —
    /// only the instructions governing it change for subsequent turns.
    pub async fn switch_system_prompt(
        &self,
        id: &SessionId,
        new_prompt: &str,
    ) -> Result<(), CoreError> {
        let messages = self.get_messages(id).await?;
        let compactable = self.get_compactable_flags(id).await?;

        let first_non_system = messages
            .iter()
            .position(|m| !matches!(m, Message::System(_)))
            .unwrap_or(messages.len());

        let mut new_messages = Vec::with_capacity(messages.len() - first_non_system + 1);
        new_messages.push(Message::System(new_prompt.into()));
        new_messages.extend(messages[first_non_system..].iter().cloned());

        let mut new_flags = Vec::with_capacity(new_messages.len());
        new_flags.push(true);
        new_flags
            .extend(compactable.get(first_non_system..).map(<[bool]>::to_vec).unwrap_or_default());

        // Timestamps are cosmetic (used only for /recent's anchor filter);
        // stamping the whole rebuilt list with "now" rather than threading
        // original per-message times through avoids adding a new getter
        // just for this.
        let new_times = vec![chrono::Utc::now(); new_messages.len()];

        self.replace_messages_with_meta(id, new_messages, new_flags, new_times).await
    }

    /// Records a trajectory event to the session's persistent store.
    /// Silently succeeds if persistence is not configured for this session.
    pub async fn record_event(
        &self,
        id: &SessionId,
        event: TrajectoryEvent,
    ) -> Result<(), CoreError> {
        let store = {
            let sessions = self.sessions.read().await;
            let session =
                sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.store.clone()
        };
        if let Some(store) = store {
            let persist_guard = self.persist_guard(id).await;
            let _held = persist_guard.lock().await;
            Self::persist_blocking(move || store.append_event(&event)).await?;
        }
        Ok(())
    }

    /// Records a file-change record to the session's `changes.jsonl`.
    /// Silently succeeds if persistence is not configured for this session.
    pub async fn record_change(
        &self,
        id: &SessionId,
        record: serde_json::Value,
    ) -> Result<(), CoreError> {
        let store = {
            let sessions = self.sessions.read().await;
            let session =
                sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.store.clone()
        };
        if let Some(store) = store {
            let persist_guard = self.persist_guard(id).await;
            let _held = persist_guard.lock().await;
            Self::persist_blocking(move || store.append_change(&record)).await?;
        }
        Ok(())
    }

    /// Every file-change record persisted for `id`, oldest first. Empty when
    /// the session has no store or no changes. Reads the store directly (and
    /// does not require the session to be loaded) so replaying history never
    /// fails because of it.
    pub async fn load_changes(&self, id: &SessionId) -> Vec<serde_json::Value> {
        let store = {
            let sessions = self.sessions.read().await;
            sessions.get(id).and_then(|s| s.store.clone())
        };
        match store {
            Some(store) => {
                tokio::task::spawn_blocking(move || store.load_changes()).await.unwrap_or_default()
            }
            None => Vec::new(),
        }
    }

    /// Every trajectory event persisted for `id`, oldest first. Empty when the session has no
    /// store or nothing recorded. Like [`Self::load_changes`] it reads the store directly, so
    /// replaying history never fails because of it.
    pub async fn load_trajectory(&self, id: &SessionId) -> Vec<TrajectoryEvent> {
        let store = {
            let sessions = self.sessions.read().await;
            sessions.get(id).and_then(|s| s.store.clone())
        };
        match store {
            Some(store) => tokio::task::spawn_blocking(move || store.load_trajectory().ok())
                .await
                .ok()
                .flatten()
                .unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// The trajectory events for calls `code_exec` scripts made in `id`, oldest first. Unlike
    /// [`Self::load_trajectory`] it parses only those: see
    /// [`SessionStore::load_nested_trajectory`].
    pub async fn load_nested_trajectory(&self, id: &SessionId) -> Vec<TrajectoryEvent> {
        let store = {
            let sessions = self.sessions.read().await;
            sessions.get(id).and_then(|s| s.store.clone())
        };
        match store {
            Some(store) => tokio::task::spawn_blocking(move || store.load_nested_trajectory())
                .await
                .unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// Records a provider I/O event to the session's persistent store.
    /// Silently succeeds if persistence is not configured for this session.
    pub async fn record_io_event(
        &self,
        id: &SessionId,
        event: ProviderIoEvent,
    ) -> Result<(), CoreError> {
        let store = {
            let sessions = self.sessions.read().await;
            let session =
                sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.store.clone()
        };
        if let Some(store) = store {
            let persist_guard = self.persist_guard(id).await;
            let _held = persist_guard.lock().await;
            Self::persist_blocking(move || store.append_io_event(&event)).await?;
        }
        Ok(())
    }

    /// Records a single streaming chunk to the session's `io.jsonl`. This is
    /// called on the hot path — for every text/reasoning/tool-call delta —
    /// so callers should ensure the session has persistence configured before
    /// calling.
    pub async fn record_io_stream_chunk(
        &self,
        id: &SessionId,
        seq: u64,
        delta_type: &str,
        content: &str,
    ) -> Result<(), CoreError> {
        let store = {
            let sessions = self.sessions.read().await;
            let session =
                sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.store.clone()
        };
        if let Some(store) = store {
            let event = ProviderIoEvent::StreamChunk {
                timestamp: chrono::Utc::now().to_rfc3339(),
                seq,
                delta_type: delta_type.to_string(),
                content: content.to_string(),
            };
            let persist_guard = self.persist_guard(id).await;
            let _held = persist_guard.lock().await;
            Self::persist_blocking(move || store.append_io_event(&event)).await?;
        }
        Ok(())
    }

    /// Records a provider *request* to `io.jsonl`, logging only the messages
    /// appended since the previous request. `rendered` is the full request as
    /// serialized JSON messages; the longest leading run identical to the
    /// previously-logged request is elided and reported as `base_count`, so a
    /// growing conversation is not re-serialized in full on every turn.
    pub async fn record_io_request(
        &self,
        id: &SessionId,
        rendered: Vec<serde_json::Value>,
    ) -> Result<(), CoreError> {
        let persist_guard = self.persist_guard(id).await;
        let _held = persist_guard.lock().await;

        let prepared = {
            let mut sessions = self.sessions.write().await;
            let session =
                sessions.get_mut(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;

            let fingerprints: Vec<u64> = rendered.iter().map(fingerprint_message).collect();
            let base_count = session
                .io_logged_fingerprints
                .iter()
                .zip(fingerprints.iter())
                .take_while(|(a, b)| a == b)
                .count();

            let store_write = session.store.clone().map(|store| {
                let tail = rendered[base_count..].to_vec();
                let event = ProviderIoEvent::Request {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    message_count: rendered.len(),
                    base_count,
                    messages: serde_json::Value::Array(tail),
                };
                (store, event)
            });
            session.io_logged_fingerprints = fingerprints;
            store_write
        };
        if let Some((store, event)) = prepared {
            Self::persist_blocking(move || store.append_io_event(&event)).await?;
        }
        Ok(())
    }

    /// Returns the path of the session's diagnostic log file (`drift.log` in
    /// the session directory), or `None` if persistence is not configured.
    pub async fn session_log_path(&self, id: &SessionId) -> Option<std::path::PathBuf> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(id)?;
        session.store.as_ref().map(|store| store.session_dir().join("drift.log"))
    }

    /// Returns the directory receiving spilled oversized tool outputs
    /// (`outputs/` under the session directory), or `None` when the session
    /// has no persistent store (e.g. `--no-session-persistence`).
    pub async fn session_outputs_dir(&self, id: &SessionId) -> Option<std::path::PathBuf> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(id)?;
        session.store.as_ref().map(|store| store.session_dir().join("outputs"))
    }

    /// Updates session status in persistent metadata.
    pub async fn update_session_status(
        &self,
        id: &SessionId,
        status: SessionStatus,
    ) -> Result<(), CoreError> {
        let store = {
            let sessions = self.sessions.read().await;
            let session =
                sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.store.clone()
        };
        if let Some(store) = store {
            let persist_guard = self.persist_guard(id).await;
            let _held = persist_guard.lock().await;
            Self::persist_blocking(move || {
                let metadata = store.load_metadata()?;
                store.write_metadata(&SessionMetadata { status, ..metadata })
            })
            .await?;
        }
        Ok(())
    }

    /// Reads a session's persisted `SessionMetadata`, if persistence is
    /// configured for it. Used to source fields that must stay
    /// field-for-field consistent with `session/list`'s output (e.g.
    /// `created_at`) from the same single source of truth -- the persisted
    /// metadata file -- rather than a separately-tracked in-memory copy
    /// that can drift out of sync with it (see `Session.created_at`'s
    /// `u64`-seconds-precision vs `SessionMetadata.created_at`'s
    /// full-precision RFC3339 string, which used to diverge for exactly
    /// this reason). Returns `None` if the session doesn't exist, has no
    /// persistent store, or its metadata can't be read.
    pub async fn get_persisted_metadata(&self, id: &SessionId) -> Option<SessionMetadata> {
        let store = {
            let sessions = self.sessions.read().await;
            sessions.get(id)?.store.clone()?
        };
        tokio::task::spawn_blocking(move || store.load_metadata().ok()).await.ok().flatten()
    }

    /// Sets the model name for the session in persistent metadata.
    pub async fn set_session_model(&self, id: &SessionId, model: String) -> Result<(), CoreError> {
        let store = {
            let sessions = self.sessions.read().await;
            let session =
                sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.store.clone()
        };
        if let Some(store) = store {
            let persist_guard = self.persist_guard(id).await;
            let _held = persist_guard.lock().await;
            Self::persist_blocking(move || {
                let metadata = store.load_metadata()?;
                store.write_metadata(&SessionMetadata { model: Some(model), ..metadata })
            })
            .await?;
        }
        Ok(())
    }

    /// Sets the session's own working directory: the IN-MEMORY `Session.cwd`
    /// (what `SessionContext.cwd` actually reads on every tool call) AND,
    /// when persistence is configured, the persisted `SessionMetadata.cwd`
    /// (so a restored session recovers its own directory across a restart).
    ///
    /// **Callers must only ever call this at session creation** (ACP
    /// `session/new`) -- never on `session/load`/`session/resume`. A
    /// session's on-disk storage path (`~/.drift/sessions/<project>/<id>/`)
    /// is derived from the *creation-time* project directory; changing
    /// `cwd` later would silently desync the session from the directory
    /// its history actually belongs to, even though its storage path never
    /// moves. This is why there is no `set_session_cwd` call anywhere in
    /// `handle_load_session`/`handle_resume_session` -- see those handlers'
    /// doc comments in `acp_server.rs`.
    pub async fn set_session_cwd(
        &self,
        id: &SessionId,
        cwd: std::path::PathBuf,
    ) -> Result<(), CoreError> {
        let store = {
            let mut sessions = self.sessions.write().await;
            let session =
                sessions.get_mut(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.cwd = Some(cwd.clone());
            session.store.clone()
        };
        if let Some(store) = store {
            let persist_guard = self.persist_guard(id).await;
            let _held = persist_guard.lock().await;
            Self::persist_blocking(move || {
                let metadata = store.load_metadata()?;
                store.write_metadata(&SessionMetadata {
                    cwd: Some(cwd.to_string_lossy().into_owned()),
                    ..metadata
                })
            })
            .await?;
        }
        Ok(())
    }

    /// Sets the mode for the session in persistent metadata.
    pub async fn set_session_mode(&self, id: &SessionId, mode: String) -> Result<(), CoreError> {
        let store = {
            let sessions = self.sessions.read().await;
            let session =
                sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.store.clone()
        };
        if let Some(store) = store {
            let persist_guard = self.persist_guard(id).await;
            let _held = persist_guard.lock().await;
            Self::persist_blocking(move || {
                let metadata = store.load_metadata()?;
                store.write_metadata(&SessionMetadata { mode: Some(mode), ..metadata })
            })
            .await?;
        }
        Ok(())
    }

    /// Sets the session's human-readable title (`SessionMetadata.name`) in
    /// persistent metadata, so it survives a restart and is reflected on the
    /// next `session/list`. The in-memory `Session.name` is deliberately left
    /// untouched: `session/list` (`list_persisted_sessions`) always reads
    /// straight from disk metadata rather than the in-memory session, so
    /// keeping both in sync would add state with no observable effect. A
    /// session with no persistent store (e.g. `--no-session-persistence`)
    /// silently no-ops, matching every other `set_session_*` setter here.
    pub async fn set_session_title(&self, id: &SessionId, title: String) -> Result<(), CoreError> {
        let store = {
            let sessions = self.sessions.read().await;
            let session =
                sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.store.clone()
        };
        if let Some(store) = store {
            let persist_guard = self.persist_guard(id).await;
            let _held = persist_guard.lock().await;
            Self::persist_blocking(move || {
                let metadata = store.load_metadata()?;
                store.write_metadata(&SessionMetadata { name: title, ..metadata })
            })
            .await?;
        }
        Ok(())
    }

    /// Sets a configuration option for the session in persistent metadata.
    pub async fn set_session_config_option(
        &self,
        id: &SessionId,
        config_id: &str,
        value: &str,
    ) -> Result<(), CoreError> {
        let persist_guard = self.persist_guard(id).await;
        let _held = persist_guard.lock().await;
        let store = {
            let sessions = self.sessions.read().await;
            let session =
                sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.store.clone()
        };
        if let Some(store) = store {
            let config_id = config_id.to_string();
            let value = value.to_string();
            Self::persist_blocking(move || {
                let mut metadata = store.load_metadata()?;
                metadata.config.insert(config_id, value);
                store.write_metadata(&metadata)
            })
            .await?;
        }
        let mut sessions = self.sessions.write().await;
        let session =
            sessions.get_mut(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
        session.config.insert(config_id.to_string(), value.to_string());
        Ok(())
    }

    /// Read the live value without disk I/O, including in nonpersistent sessions.
    pub async fn session_config_option(&self, id: &SessionId, config_id: &str) -> Option<String> {
        self.sessions.read().await.get(id)?.config.get(config_id).cloned()
    }

    /// Returns whether persistence is configured for this manager.
    pub fn has_persistence(&self) -> bool {
        self.persistence.is_some()
    }

    /// Searches every project folder under `base_dir/sessions/` for one
    /// containing session `id`, returning an opened (non-mutating --
    /// see [`SessionStore::open`]'s doc) store for the first match. `None`
    /// if no project has a session by this id at all. Used by
    /// [`Self::restore_session`]'s cross-project fallback.
    fn find_session_store_in_any_project(
        base_dir: &std::path::Path,
        id: &str,
    ) -> Option<SessionStore> {
        let projects = SessionStore::list_projects(base_dir).ok()?;
        projects.into_iter().find_map(|project_name| {
            let store = SessionStore::open(base_dir, &project_name, id);
            store.load_metadata().is_ok().then_some(store)
        })
    }

    /// Checks if a session exists on disk (via its metadata file) but not in memory,
    /// and restores it. Returns `Some(session)` on successful restore, `None` if the
    /// session doesn't exist on disk or is already in memory.
    ///
    /// Looks first under this manager's own `project_name` (the common
    /// case, and the fast path -- no directory scan needed), then, if not
    /// found there, falls back to searching every project folder under
    /// `base_dir/sessions/` for the id. This fallback is what makes a
    /// session created for one cwd (see `create_session_for_cwd`'s doc)
    /// still resumable from a *different* process whose own launch-time
    /// project happens not to match -- e.g. `--session <id>` invoked from
    /// a shell in a different directory than the one the session's
    /// `session/new` request specified, or an ACP client resuming an id it
    /// only knows from a prior `session/list` that spanned every project.
    pub async fn restore_session(&self, id: &SessionId) -> Option<Session> {
        match self.load_session(id).await {
            LoadOutcome::Restored => self.get_session(id).await.ok(),
            LoadOutcome::AlreadyLoaded | LoadOutcome::NotFound => None,
        }
    }

    /// Whether `id` is in memory, restoring it from disk first if it is only
    /// saved there. Never creates a session.
    pub async fn ensure_loaded(&self, id: &SessionId) -> bool {
        self.load_session(id).await != LoadOutcome::NotFound
    }

    /// Brings `id` into memory if it is only saved on disk, and says which of
    /// the three cases this was.
    ///
    /// Unlike [`Self::restore_session`] it hands back no copy of the history,
    /// and it tells a session someone else restored a moment ago
    /// ([`LoadOutcome::AlreadyLoaded`]) from one that does not exist: of two
    /// callers loading the same session at once, exactly one restores it and
    /// neither is told it is missing.
    ///
    /// Restores of one session take turns (under its persist guard), and the
    /// one that waited finds the session already there, so a history is read
    /// and repaired once and a restored session is never swapped for another
    /// copy of itself. The reading and parsing run on the blocking pool: a
    /// long history takes long enough to stall every other session's work on
    /// that runtime thread otherwise.
    pub async fn load_session(&self, id: &SessionId) -> LoadOutcome {
        if self.session_exists(id).await {
            return LoadOutcome::AlreadyLoaded;
        }
        let Some(config) = self.persistence.clone() else { return LoadOutcome::NotFound };
        let persist_guard = self.persist_guard(id).await;
        let _held = persist_guard.lock().await;
        if self.session_exists(id).await {
            return LoadOutcome::AlreadyLoaded;
        }

        let raw_id = id.0.clone();
        let loaded = tokio::task::spawn_blocking(move || Self::read_session(&config, &raw_id))
            .await
            .ok()
            .flatten();
        let Some(session) = loaded else { return LoadOutcome::NotFound };
        info!("Restored session from disk: {} ({})", session.name, id.0);

        match self.sessions.write().await.entry(id.clone()) {
            std::collections::hash_map::Entry::Occupied(_) => LoadOutcome::AlreadyLoaded,
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(session);
                LoadOutcome::Restored
            }
        }
    }

    /// Reads a saved session into its in-memory form. Blocking.
    fn read_session(config: &PersistenceConfig, raw_id: &str) -> Option<Session> {
        // `open`, not `new`: this is a pure lookup that may well fail (the
        // id doesn't exist under this project) -- `new` would `create_dir_all`
        // even on that failure path, leaving a permanent empty directory
        // behind as a side effect of a session id that was never actually
        // found (see `SessionStore::open`'s doc).
        let primary = SessionStore::open(&config.base_dir, &config.project_name, raw_id);
        let (store, metadata) = match primary.load_metadata() {
            Ok(metadata) => (primary, metadata),
            Err(_) => {
                let store = Self::find_session_store_in_any_project(&config.base_dir, raw_id)?;
                let metadata = store.load_metadata().ok()?;
                (store, metadata)
            }
        };

        // Load messages from disk along with per-message compactable flags and
        // timestamps (legacy files default to compactable/now).
        let (mut messages, mut compactable, mut message_times) =
            store.load_messages().ok().unwrap_or_default();

        // Repair non-canonical tool-calling shapes (per-call assistant runs
        // from older drift versions, results wedged apart from their calls,
        // interrupted calls with no result) so the restored history replays
        // against any provider — OpenAI-shaped endpoints reject shapes that
        // the Anthropic-shaped provider that wrote them tolerated. The
        // normalized history is persisted at the next `save_messages`.
        let repair = crate::normalize::normalize_history(
            &mut messages,
            &mut compactable,
            &mut message_times,
        );
        if repair.changed() {
            info!(
                "Normalized restored session {}: merged {} call groups, relocated {} results, \
                 synthesized {} missing results, dropped {} orphan results",
                raw_id,
                repair.merged_call_groups,
                repair.relocated_results,
                repair.synthesized_results,
                repair.dropped_orphan_results
            );
        }
        let plan = store.load_plan().ok().unwrap_or_default();

        let created_at = chrono::DateTime::parse_from_rfc3339(&metadata.created_at)
            .map(|dt| dt.timestamp() as u64)
            .unwrap_or(0);

        Some(Session {
            id: SessionId(raw_id.to_string()),
            name: metadata.name.clone(),
            created_at,
            workflow: None,
            config: metadata.config.clone(),
            messages,
            compactable,
            message_times,
            store: Some(Arc::new(store)),
            parent_id: metadata
                .project_name
                .strip_suffix("/delegations")
                .map(|parent| SessionId(parent.to_string())),
            // Token totals are not persisted; a restored session re-accumulates from zero.
            token_usage: SessionTokenUsage::default(),
            last_context_tokens: 0,
            plan,
            // Recovers the session's own working directory across a
            // restart -- its *creation-time* value, persisted once by
            // `set_session_cwd` at `session/new` and never overwritten
            // since (see that method's doc comment for why). `None` for a
            // session persisted before this field existed.
            cwd: metadata.cwd.as_deref().map(std::path::PathBuf::from),
            nudges: Vec::new(),
            io_logged_fingerprints: Vec::new(),
        })
    }

    /// Saves the current message history to disk for the given session.
    pub async fn save_messages(&self, id: &SessionId) -> Result<(), CoreError> {
        let persist_guard = self.persist_guard(id).await;
        let _held = persist_guard.lock().await;
        let snapshot = {
            let sessions = self.sessions.read().await;
            let session =
                sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.store.clone().map(|store| {
                (
                    store,
                    session.messages.clone(),
                    session.compactable.clone(),
                    session.message_times.clone(),
                )
            })
        };
        if let Some((store, messages, compactable, times)) = snapshot {
            Self::persist_blocking(move || store.save_messages(&messages, &compactable, &times))
                .await?;
        }
        Ok(())
    }

    /// Applies a plan op to the session and persists the plan. Returns just
    /// the affected item for `Add`/`Update`/`Close` (full content/status
    /// included), or the full sorted plan for `List`. An unknown-id op maps
    /// to `CoreError::PlanError`.
    pub async fn apply_plan_op(
        &self,
        id: &SessionId,
        op: crate::plan::PlanOp,
    ) -> Result<crate::plan::PlanOpResult, CoreError> {
        let persist_guard = self.persist_guard(id).await;
        let _held = persist_guard.lock().await;

        let (result, snapshot) = {
            let mut sessions = self.sessions.write().await;
            let session =
                sessions.get_mut(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            let result = crate::plan::apply(&mut session.plan, op).map_err(CoreError::PlanError)?;
            (result, session.store.clone().map(|store| (store, session.plan.clone())))
        };
        if let Some((store, plan)) = snapshot
            && let Err(e) = Self::persist_blocking(move || store.save_plan(&plan)).await
        {
            tracing::warn!("Failed to persist plan for session {}: {}", id.0, e);
        }
        Ok(result)
    }

    /// Returns the session's plan, sorted by order then id.
    pub async fn get_plan(&self, id: &SessionId) -> Result<Vec<crate::plan::PlanItem>, CoreError> {
        let sessions = self.sessions.read().await;
        let session = sessions.get(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
        Ok(crate::plan::sorted(&session.plan))
    }

    /// Clears the plan and persists the empty plan.
    pub async fn clear_plan(&self, id: &SessionId) -> Result<(), CoreError> {
        let persist_guard = self.persist_guard(id).await;
        let _held = persist_guard.lock().await;

        let snapshot = {
            let mut sessions = self.sessions.write().await;
            let session =
                sessions.get_mut(id).ok_or_else(|| CoreError::SessionNotFound(id.0.clone()))?;
            session.plan.clear();
            session.store.clone().map(|store| (store, session.plan.clone()))
        };
        if let Some((store, plan)) = snapshot
            && let Err(e) = Self::persist_blocking(move || store.save_plan(&plan)).await
        {
            tracing::warn!("Failed to persist cleared plan for session {}: {}", id.0, e);
        }
        Ok(())
    }

    /// Whether the session has any non-closed plan item. False when the session
    /// is unknown.
    pub async fn has_open_plan_items(&self, id: &SessionId) -> bool {
        let sessions = self.sessions.read().await;
        sessions.get(id).map(|s| crate::plan::has_open(&s.plan)).unwrap_or(false)
    }

    /// Sets the session's auto-nudge configuration for `config.condition`,
    /// replacing any previous config for the same condition. Configs for other
    /// conditions are untouched — the conditions are independent (runtime-only,
    /// not persisted). No-op when the session is unknown.
    pub async fn set_nudge(&self, id: &SessionId, config: NudgeConfig) {
        let mut sessions = self.sessions.write().await;
        if let Some(session) = sessions.get_mut(id) {
            session.nudges.retain(|c| c.condition != config.condition);
            session.nudges.push(config);
        }
    }

    /// Clears every auto-nudge configuration for the session (`/nudge off`).
    /// No-op when the session is unknown.
    pub async fn clear_nudges(&self, id: &SessionId) {
        let mut sessions = self.sessions.write().await;
        if let Some(session) = sessions.get_mut(id) {
            session.nudges.clear();
        }
    }

    /// Returns the session's auto-nudge configuration for `condition`. `None`
    /// when that condition is not configured (the default) or when the session
    /// is unknown.
    pub async fn get_nudge(
        &self,
        id: &SessionId,
        condition: NudgeCondition,
    ) -> Option<NudgeConfig> {
        let sessions = self.sessions.read().await;
        sessions.get(id).and_then(|s| s.nudges.iter().find(|c| c.condition == condition).cloned())
    }

    /// Returns every configured auto-nudge for the session, in configuration
    /// order. Empty when disabled or when the session is unknown.
    pub async fn get_nudges(&self, id: &SessionId) -> Vec<NudgeConfig> {
        let sessions = self.sessions.read().await;
        sessions.get(id).map(|s| s.nudges.clone()).unwrap_or_default()
    }

    /// Lists all sessions persisted to disk for this manager's project.
    ///
    /// Reads metadata for each session directory. Returns an empty Vec when
    /// persistence is not configured or no sessions exist on disk.
    pub async fn list_persisted_sessions(&self) -> Result<Vec<SessionMetadata>, CoreError> {
        Ok(self.list_persisted_session_entries().await?.into_iter().map(|e| e.metadata).collect())
    }

    /// Like [`list_persisted_sessions`](Self::list_persisted_sessions), but
    /// additionally reports each session's own `cwd` (from its persisted
    /// metadata, never the process-wide cwd -- see [`Self::set_session_cwd`]'s
    /// doc for why a session's `cwd` is fixed at creation), genuine
    /// last-activity timestamp (the mtime of its `messages.json`, not its
    /// `created_at`), and message count. Used by `session/list`'s ACP
    /// handler, which needs all of this and would otherwise have to re-open
    /// every session's `SessionStore` a second time to get it.
    ///
    /// Scoped to this manager's own project only (its `project_name` at
    /// construction, derived from the cwd the process was started in) --
    /// see [`Self::list_all_persisted_session_entries`] for every project
    /// under `base_dir`.
    pub async fn list_persisted_session_entries(&self) -> Result<Vec<SessionListEntry>, CoreError> {
        let Some(config) = self.persistence.as_ref() else {
            return Ok(Vec::new());
        };
        Self::list_project_session_entries(&config.base_dir, &config.project_name, true)
    }

    /// Like [`list_persisted_session_entries`](Self::list_persisted_session_entries),
    /// but scans every project folder under `base_dir/sessions/`, not just
    /// this manager's own `project_name`. Used by `session/list`'s ACP
    /// handler when the request's `cwd` filter is omitted: per the ACP
    /// spec, an unfiltered `session/list` lists *every* session the client
    /// might want to resume, and a project is just an on-disk grouping by
    /// the directory a session happened to be created from -- not a scope
    /// a client should have to already know about to discover a session in
    /// a different one. Returns an empty Vec when persistence is not
    /// configured or the `sessions/` directory does not exist yet.
    pub async fn list_all_persisted_session_entries(
        &self,
    ) -> Result<Vec<SessionListEntry>, CoreError> {
        self.scan_session_entries(true)
    }

    /// List titles, working directories and timestamps for the web sidebar.
    /// Message counts and last-user timestamps are omitted from the wire
    /// response so each poll can skip deserializing all saved transcripts.
    pub async fn list_session_summaries(&self) -> Result<Vec<SessionListEntry>, CoreError> {
        let manager = self.clone();
        tokio::task::spawn_blocking(move || manager.scan_session_entries(false))
            .await
            .map_err(|e| CoreError::MemoryError(format!("session list scan: {e}")))?
    }

    fn scan_session_entries(
        &self,
        include_history: bool,
    ) -> Result<Vec<SessionListEntry>, CoreError> {
        let Some(config) = self.persistence.as_ref() else {
            return Ok(Vec::new());
        };
        let mut entries = Vec::new();
        for project_name in SessionStore::list_projects(&config.base_dir)? {
            entries.extend(Self::list_project_session_entries(
                &config.base_dir,
                &project_name,
                include_history,
            )?);
        }
        Ok(entries)
    }

    /// Shared implementation behind
    /// [`list_persisted_session_entries`](Self::list_persisted_session_entries)
    /// and [`list_all_persisted_session_entries`](Self::list_all_persisted_session_entries):
    /// lists every session under one specific `(base_dir, project_name)`
    /// pair.
    fn list_project_session_entries(
        base_dir: &std::path::Path,
        project_name: &str,
        include_history: bool,
    ) -> Result<Vec<SessionListEntry>, CoreError> {
        let ids = SessionStore::list_sessions(base_dir, project_name)?;
        let mut entries = Vec::with_capacity(ids.len());
        for id in ids {
            // Read-only: every `id` here already exists as a real directory
            // (just listed by `list_sessions`), but `open` (not `new`) is
            // still correct -- this loop never writes, so there's no reason
            // to route it through the mutating constructor.
            let store = SessionStore::open(base_dir, project_name, &id);
            let Ok(metadata) = store.load_metadata() else {
                continue;
            };
            let last_activity_at = store.last_activity_at();
            if !include_history {
                entries.push(SessionListEntry {
                    metadata,
                    last_activity_at,
                    message_count: 0,
                    last_user_message_at: None,
                });
                continue;
            }
            let (messages, _compactable, times) =
                store.load_messages().unwrap_or_else(|_| (Vec::new(), Vec::new(), Vec::new()));
            let message_count = messages.len();
            // Same derivation as `AcpServer::build_session_metadata_meta`'s
            // `lastUserMessageAt` (session/load, session/resume): the most
            // recent `Message::User` entry specifically, not just the last
            // message of any kind -- kept consistent between the two so a
            // client sees the same value in a list entry as it would after
            // loading that same session.
            let last_user_message_at = messages
                .iter()
                .zip(times.iter())
                .rev()
                .find(|(m, _)| matches!(m, Message::User(_)))
                .map(|(_, ts)| *ts);
            entries.push(SessionListEntry {
                metadata,
                last_activity_at,
                message_count,
                last_user_message_at,
            });
        }
        Ok(entries)
    }

    /// Closes a session: persists final state, marks it `Completed`, and
    /// removes it from the in-memory map.
    ///
    /// The session remains on disk and can be restored later via
    /// [`restore_session`](Self::restore_session).
    pub async fn close_session(&self, id: &SessionId) -> Result<(), CoreError> {
        self.set_tool_catalog(id, None);
        self.envs.remove(id);
        let persist_guard = self.persist_guard(id).await;
        let _held = persist_guard.lock().await;

        let snapshot = {
            let sessions = self.sessions.read().await;
            sessions.get(id).and_then(|session| {
                session.store.clone().map(|store| {
                    (
                        store,
                        session.messages.clone(),
                        session.compactable.clone(),
                        session.message_times.clone(),
                    )
                })
            })
        };
        if let Some((store, messages, compactable, times)) = snapshot {
            Self::persist_blocking(move || {
                store.save_messages(&messages, &compactable, &times)?;
                if let Ok(metadata) = store.load_metadata() {
                    store.write_metadata(&SessionMetadata {
                        status: SessionStatus::Completed,
                        ..metadata
                    })?;
                }
                Ok(())
            })
            .await?;
        }
        drop(_held);

        let mut sessions = self.sessions.write().await;
        sessions.remove(id);
        info!("Closed session: {}", id.0);
        Ok(())
    }

    /// Returns the per-session turn mutex, creating it on first use. A caller
    /// running a full turn (`session/prompt`, a workflow run, or a
    /// `schedule_wakeup` re-entry) or a compaction should hold this for its
    /// entire duration so at most one of either ever runs per session at a
    /// time -- see the field doc on `turn_locks` for why.
    pub async fn turn_guard(&self, id: &SessionId) -> Arc<tokio::sync::Mutex<()>> {
        {
            let locks = self.turn_locks.read().await;
            if let Some(lock) = locks.get(id) {
                return Arc::clone(lock);
            }
        }
        let mut locks = self.turn_locks.write().await;
        Arc::clone(locks.entry(id.clone()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))))
    }

    /// Returns the per-session persistence mutex, creating it on first use --
    /// see the field doc on `persist_locks` for what it guards and why it is
    /// a separate lock from `turn_guard`.
    async fn persist_guard(&self, id: &SessionId) -> Arc<tokio::sync::Mutex<()>> {
        {
            let locks = self.persist_locks.read().await;
            if let Some(lock) = locks.get(id) {
                return Arc::clone(lock);
            }
        }
        let mut locks = self.persist_locks.write().await;
        Arc::clone(locks.entry(id.clone()).or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))))
    }

    /// Runs a blocking `SessionStore` write (`save_messages`, `append_event`,
    /// `write_metadata`, ...) on a dedicated blocking thread, not an async
    /// runtime worker thread.
    ///
    /// This exists because every one of those writes ends in
    /// [`atomic_write`](crate::persistence), which does a synchronous
    /// `File::create` + `write_all` + `fsync` + `rename` -- real blocking
    /// syscalls, `fsync` especially. Calling that directly inside an `async
    /// fn` (the previous behavior of every method below) blocked whatever
    /// tokio worker thread happened to be running it for the full duration
    /// of those syscalls.
    ///
    /// Callers must acquire [`Self::persist_guard`] themselves and hold it
    /// across both their in-memory mutation and this call: this method only
    /// performs the blocking write, it does not serialize concurrent callers
    /// on its own. Holding the *session's own* persist guard (never
    /// `self.sessions`) across both halves guarantees a session's disk writes
    /// apply in the same order its in-memory mutations did, while never
    /// blocking an unrelated reader of `self.sessions` (a slash command's
    /// `get_session`/`get_messages`, `/recent`, `/delegate`) behind a save
    /// that is mid-`fsync` -- which is what made ACP mode's slash commands
    /// visibly stall while a turn was actively persisting messages on every
    /// tool-call round and assistant response.
    async fn persist_blocking<F>(write: F) -> Result<(), CoreError>
    where
        F: FnOnce() -> Result<(), CoreError> + Send + 'static,
    {
        tokio::task::spawn_blocking(write)
            .await
            .map_err(|e| CoreError::MemoryError(format!("persistence task panicked: {e}")))?
    }

    /// Registers a new running background task for `id`, returning its
    /// generated session-scoped id (e.g. "task-3"), the
    /// [`tokio_util::sync::CancellationToken`] a caller can later trip via
    /// [`cancel_background_task`](Self::cancel_background_task), and the
    /// [`crate::background_task::ProgressHandle`] the caller should hand to
    /// the running task so it can report live progress (e.g. fetched/pending
    /// counts) back without any channel/tokio plumbing -- just a shared
    /// `RwLock` cell the task writes into and `/task` reads from.
    pub async fn register_background_task(
        &self,
        id: &SessionId,
        kind: &str,
        description: String,
    ) -> (String, tokio_util::sync::CancellationToken, crate::background_task::ProgressHandle) {
        let task_id = {
            let mut counters = self.background_task_counters.write().await;
            let counter = counters.entry(id.clone()).or_insert(0);
            *counter += 1;
            format!("task-{counter}")
        };

        let (info, cancel_token, progress) =
            BackgroundTaskInfo::new(task_id.clone(), kind.to_string(), description);

        let mut tasks = self.background_tasks.write().await;
        tasks.entry(id.clone()).or_default().push(info);

        (task_id, cancel_token, progress)
    }

    /// Marks a task's final status and result summary. No-op if the session
    /// or task id is unknown (e.g. already cleaned up) — callers should not
    /// treat this as an error.
    pub async fn complete_background_task(
        &self,
        id: &SessionId,
        task_id: &str,
        status: BackgroundTaskStatus,
        summary: Option<String>,
    ) {
        let mut tasks = self.background_tasks.write().await;
        if let Some(list) = tasks.get_mut(id)
            && let Some(task) = list.iter_mut().find(|t| t.id == task_id)
        {
            task.status = status;
            task.finished_at = Some(chrono::Utc::now());
            task.result_summary = summary;
        }
    }

    /// Returns all tasks (running and finished) recorded for this session,
    /// oldest first. Empty when the session has no background tasks (or is
    /// unknown).
    pub async fn list_background_tasks(&self, id: &SessionId) -> Vec<BackgroundTaskInfo> {
        let tasks = self.background_tasks.read().await;
        tasks.get(id).cloned().unwrap_or_default()
    }

    /// Cancels a running task by id via its `CancellationToken` and removes
    /// it from the session's task list immediately -- a cancelled task has
    /// no useful history to keep around (unlike `Completed`/`Failed`, there
    /// is no result to inspect), so `/task` simply stops listing it rather
    /// than retaining a `Cancelled` entry. The background job's own
    /// eventual `complete_background_task` call (once its `tokio::select!`
    /// observes the cancellation) becomes a no-op against the now-missing
    /// id, which is the documented, safe behavior for an unknown task.
    ///
    /// Errors if the session has no such task id, or if the task is not
    /// currently `Running` (already finished).
    pub async fn cancel_background_task(
        &self,
        id: &SessionId,
        task_id: &str,
    ) -> Result<(), CoreError> {
        let mut tasks = self.background_tasks.write().await;
        let list = tasks
            .get_mut(id)
            .ok_or_else(|| CoreError::LoopExecutionError(format!("no such task: {task_id}")))?;
        let pos = list
            .iter()
            .position(|t| t.id == task_id)
            .ok_or_else(|| CoreError::LoopExecutionError(format!("no such task: {task_id}")))?;
        if list[pos].status != BackgroundTaskStatus::Running {
            return Err(CoreError::LoopExecutionError(format!(
                "task {task_id} is not running (status: {:?})",
                list[pos].status
            )));
        }
        let task = list.remove(pos);
        task.cancel_token.cancel();
        Ok(())
    }

    /// Cancels every running background task of `id`, and drops them from its task list, as a
    /// session that is closing or being deleted must: nothing is left to report to, and a command
    /// that outlived its session would run unseen. Returns how many were running.
    pub async fn cancel_all_background_tasks(&self, id: &SessionId) -> usize {
        let mut tasks = self.background_tasks.write().await;
        let Some(list) = tasks.get_mut(id) else { return 0 };
        let mut cancelled = 0;
        list.retain(|t| {
            if t.status == BackgroundTaskStatus::Running {
                t.cancel_token.cancel();
                cancelled += 1;
                false
            } else {
                true
            }
        });
        cancelled
    }

    /// [`Self::cancel_all_background_tasks`] for every session, for a process that is exiting.
    pub async fn cancel_every_background_task(&self) -> usize {
        let ids: Vec<SessionId> = self.background_tasks.read().await.keys().cloned().collect();
        let mut total = 0;
        for id in ids {
            total += self.cancel_all_background_tasks(&id).await;
        }
        total
    }

    /// Allocates the next session-scoped, monotonic delegation id for
    /// `parent_id` (e.g. "1", then "2", ...) -- a bare number, short enough
    /// to type as `/delegate 1 ...`. Split out from
    /// [`Self::register_delegation`] so a caller that needs to derive the
    /// delegation's sub-session id FROM this same id (see
    /// `AcpServer`'s `delegate` tool handler) can do so before the
    /// sub-session itself is created, keeping the friendly `/delegate <id>`
    /// handle and the actual persisted session id consistent with each
    /// other instead of two independently-generated identifiers for what a
    /// user perceives as one thing.
    pub async fn allocate_delegation_id(&self, parent_id: &SessionId) -> String {
        let mut counters = self.delegation_counters.write().await;
        let counter = counters.entry(parent_id.clone()).or_insert(0);
        *counter += 1;
        counter.to_string()
    }

    /// Registers a new running delegation for `parent_id` under the
    /// already-allocated `deleg_id` (see [`Self::allocate_delegation_id`]),
    /// returning it back unchanged for convenience, the
    /// [`tokio_util::sync::CancellationToken`] a caller can later trip via
    /// [`cancel_delegation`](Self::cancel_delegation), the
    /// `mpsc::UnboundedReceiver` the delegation's own background
    /// tool-calling loop should poll between turns for forwarded user
    /// input, and the [`crate::delegation::DelegationQueue`] to push
    /// rendered output into while the parent session is not focused on it.
    #[allow(clippy::type_complexity)]
    pub async fn register_delegation(
        &self,
        parent_id: &SessionId,
        deleg_id: String,
        sub_session_id: SessionId,
        prompt: String,
        provider_name: Option<String>,
    ) -> (
        String,
        tokio_util::sync::CancellationToken,
        tokio::sync::mpsc::UnboundedReceiver<aisdk::core::messages::Message>,
        crate::delegation::DelegationQueue,
    ) {
        let (info, cancel_token, mailbox_rx, queue) =
            DelegationInfo::new(deleg_id.clone(), sub_session_id, prompt, provider_name);

        let mut delegations = self.delegations.write().await;
        delegations.entry(parent_id.clone()).or_default().push(info);

        (deleg_id, cancel_token, mailbox_rx, queue)
    }

    /// Marks a delegation's final status and result summary. No-op if the
    /// parent session or delegation id is unknown.
    pub async fn complete_delegation(
        &self,
        parent_id: &SessionId,
        deleg_id: &str,
        status: BackgroundTaskStatus,
        summary: Option<String>,
    ) {
        let mut delegations = self.delegations.write().await;
        if let Some(list) = delegations.get_mut(parent_id)
            && let Some(deleg) = list.iter_mut().find(|d| d.id == deleg_id)
        {
            deleg.status = status;
            deleg.finished_at = Some(chrono::Utc::now());
            deleg.result_summary = summary;
        }
    }

    /// Returns all delegations (running and finished) recorded for
    /// `parent_id`, oldest first. Empty when the session has none (or is
    /// unknown).
    pub async fn list_delegations(&self, parent_id: &SessionId) -> Vec<DelegationInfo> {
        let delegations = self.delegations.read().await;
        delegations.get(parent_id).cloned().unwrap_or_default()
    }

    /// Every recorded delegation keyed by its sub-session, with its parent.
    pub async fn delegations_by_sub_session(
        &self,
    ) -> HashMap<SessionId, (SessionId, DelegationInfo)> {
        let delegations = self.delegations.read().await;
        delegations
            .iter()
            .flat_map(|(parent, list)| {
                list.iter().map(|d| (d.sub_session_id.clone(), (parent.clone(), d.clone())))
            })
            .collect()
    }

    /// Counts what is still running across **every** session, for a process that must decide
    /// whether it is idle (a multi-user worker's heartbeat). Finished and cancelled entries do not
    /// count; a scheduled wakeup that has not fired yet is a running task of kind
    /// `schedule_wakeup`, counted separately because it is waiting rather than working.
    pub async fn running_work(&self) -> RunningWork {
        let mut work = RunningWork::default();
        for list in self.background_tasks.read().await.values() {
            for task in list.iter().filter(|t| t.status == BackgroundTaskStatus::Running) {
                if task.kind == SCHEDULE_WAKEUP_KIND {
                    work.pending_wakeups += 1;
                } else {
                    work.background_tasks += 1;
                }
            }
        }
        for list in self.delegations.read().await.values() {
            work.background_tasks +=
                list.iter().filter(|d| d.status == BackgroundTaskStatus::Running).count() as u32;
        }
        work
    }

    /// Returns one delegation of `parent_id`'s by id, if it exists.
    pub async fn get_delegation(
        &self,
        parent_id: &SessionId,
        deleg_id: &str,
    ) -> Option<DelegationInfo> {
        let delegations = self.delegations.read().await;
        delegations.get(parent_id)?.iter().find(|d| d.id == deleg_id).cloned()
    }

    /// Cancels a running delegation by id via its `CancellationToken`. Unlike
    /// [`cancel_background_task`](Self::cancel_background_task), the entry is
    /// *not* removed from the list -- a delegation's persisted sub-session
    /// remains inspectable/resumable on disk after cancellation, so keeping
    /// its tracking entry around (now `Cancelled`) lets `/delegate` still
    /// show it rather than making it vanish as if it never ran.
    ///
    /// Errors if the parent session has no such delegation id, or if the
    /// delegation is not currently `Running` (already finished).
    pub async fn cancel_delegation(
        &self,
        parent_id: &SessionId,
        deleg_id: &str,
    ) -> Result<(), CoreError> {
        let mut delegations = self.delegations.write().await;
        let list = delegations.get_mut(parent_id).ok_or_else(|| {
            CoreError::LoopExecutionError(format!("no such delegation: {deleg_id}"))
        })?;
        let deleg = list.iter_mut().find(|d| d.id == deleg_id).ok_or_else(|| {
            CoreError::LoopExecutionError(format!("no such delegation: {deleg_id}"))
        })?;
        if deleg.status != BackgroundTaskStatus::Running {
            return Err(CoreError::LoopExecutionError(format!(
                "delegation {deleg_id} is not running (status: {:?})",
                deleg.status
            )));
        }
        deleg.cancel_token.cancel();
        deleg.status = BackgroundTaskStatus::Cancelled;
        deleg.finished_at = Some(chrono::Utc::now());
        Ok(())
    }
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for SessionManager {
    fn clone(&self) -> Self {
        Self {
            sessions: Arc::clone(&self.sessions),
            persistence: self.persistence.clone(),
            background_tasks: Arc::clone(&self.background_tasks),
            background_task_counters: Arc::clone(&self.background_task_counters),
            delegations: Arc::clone(&self.delegations),
            delegation_counters: Arc::clone(&self.delegation_counters),
            turn_locks: Arc::clone(&self.turn_locks),
            persist_locks: Arc::clone(&self.persist_locks),
            pending_followups: Arc::clone(&self.pending_followups),
            tool_catalogs: Arc::clone(&self.tool_catalogs),
            envs: Arc::clone(&self.envs),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn variables_go_to_one_session_and_its_children_until_their_giver_leaves() {
        let m = SessionManager::new();
        let (a, b) = (m.create_session("a".into()).await, m.create_session("b".into()).await);
        m.set_session_env(&a.id, 7, vec![("K".into(), "v".into())]);
        let child = SessionId(format!("{}-1", a.id.0));
        m.create_delegation_session(&a.id, &child.0, "child".into()).await;
        assert_eq!(m.session_env(&a.id).len(), 1);
        assert_eq!(m.session_env(&child).len(), 1);
        assert!(m.session_env(&b.id).is_empty());
        m.drop_env_given_by(8);
        assert_eq!(m.session_env(&a.id).len(), 1);
        m.drop_env_given_by(7);
        assert!(m.session_env(&a.id).is_empty() && m.session_env(&child).is_empty());
    }

    #[test]
    fn processes_that_share_a_directory_are_never_given_one_id() {
        let dir = tempfile::tempdir().unwrap();
        let now = chrono::Local::now();
        let second = now.format("%Y%m%d%H%M%S").to_string();
        // Nothing but the directory is shared between the callers, as between processes.
        let mut ids: Vec<String> = std::thread::scope(|s| {
            let all: Vec<_> = (0..8)
                .map(|_| s.spawn(|| shared_session_id(dir.path(), || now).unwrap()))
                .collect();
            all.into_iter().map(|t| t.join().unwrap()).collect()
        });
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 8, "{ids:?}");
        assert!(ids.contains(&second) && ids.contains(&format!("{second}-7")), "{ids:?}");
        let later = now + chrono::Duration::seconds(1);
        let next = shared_session_id(dir.path(), || later).unwrap();
        assert_eq!(next, later.format("%Y%m%d%H%M%S").to_string());
    }

    // ---- restoring and creating under one id ---------------------------------------

    /// A manager over `dir` holding one saved session, `id`, of `count` user messages.
    async fn saved_session(dir: &std::path::Path, id: &str, count: usize) -> SessionId {
        let writer = SessionManager::with_persistence(dir.to_path_buf(), "p".into());
        let session = writer.create_session_with_id(id, "saved".into()).await;
        for i in 0..count {
            writer.add_message(&session.id, Message::User(format!("m{i}").into())).await.unwrap();
        }
        session.id
    }

    #[tokio::test]
    async fn creating_under_an_id_never_replaces_a_session_restored_meanwhile() {
        // Two requests for one saved session both find it absent from memory. The first
        // restores it; the second's restore then reports "nothing restored", and it goes on
        // to create the session. That used to swap the history for an empty one, and the
        // next append saved the empty one over the real file.
        let dir = tempfile::tempdir().unwrap();
        let id = saved_session(dir.path(), "shared", 5).await;
        let manager = SessionManager::with_persistence(dir.path().to_path_buf(), "p".into());

        assert!(manager.restore_session(&id).await.is_some());
        assert!(manager.restore_session(&id).await.is_none(), "already in memory");
        let created = manager.create_session_with_id("shared", "ACP Session".into()).await;
        assert_eq!(created.messages.len(), 5, "the restored session is handed back");
        assert_eq!(created.name, "saved");

        manager.add_message(&id, Message::User("next".into())).await.unwrap();
        let reread = SessionManager::with_persistence(dir.path().to_path_buf(), "p".into());
        reread.restore_session(&id).await.unwrap();
        assert_eq!(reread.message_count(&id).await.unwrap(), 6, "nothing on disk was lost");
        assert_eq!(reread.get_persisted_metadata(&id).await.unwrap().name, "saved");
    }

    #[tokio::test]
    async fn creating_under_an_id_with_a_workflow_keeps_an_existing_session_too() {
        let manager = SessionManager::new();
        let first = manager.create_session_with_id("w", "first".into()).await;
        manager.add_message(&first.id, Message::User("kept".into())).await.unwrap();
        let workflow = WorkflowDefinition::from_yaml("name: wf\nsteps: []\n").unwrap();
        let again =
            manager.create_session_with_id_and_workflow("w", "second".into(), workflow).await;
        assert_eq!(again.name, "first");
        assert_eq!(manager.message_count(&first.id).await.unwrap(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn many_callers_loading_one_session_all_find_it_with_its_history() {
        let dir = tempfile::tempdir().unwrap();
        let id = saved_session(dir.path(), "busy", 40).await;
        let manager = SessionManager::with_persistence(dir.path().to_path_buf(), "p".into());

        let callers: Vec<_> = (0..16)
            .map(|_| {
                let (manager, id) = (manager.clone(), id.clone());
                tokio::spawn(async move {
                    let loaded = manager.ensure_loaded(&id).await;
                    // What `session/prompt` does for an id it did not find.
                    if manager.restore_session(&id).await.is_none() {
                        manager.create_session_with_id(&id.0, "ACP Session".into()).await;
                    }
                    loaded
                })
            })
            .collect();
        for caller in callers {
            assert!(caller.await.unwrap(), "every caller sees the session loaded");
        }
        assert_eq!(manager.message_count(&id).await.unwrap(), 40);
        assert_eq!(manager.session_count().await, 1);
    }

    #[tokio::test]
    async fn ensure_loaded_is_false_only_for_a_session_that_does_not_exist() {
        let dir = tempfile::tempdir().unwrap();
        let id = saved_session(dir.path(), "here", 1).await;
        let manager = SessionManager::with_persistence(dir.path().to_path_buf(), "p".into());
        assert!(manager.ensure_loaded(&id).await, "restored");
        assert!(manager.ensure_loaded(&id).await, "already in memory");
        assert!(!manager.ensure_loaded(&SessionId("absent".into())).await);
        assert!(!manager.session_exists(&SessionId("absent".into())).await, "never created");
        assert!(!SessionManager::new().ensure_loaded(&id).await, "nowhere to restore from");
    }

    // ---- history pages and briefs --------------------------------------------------

    #[tokio::test]
    async fn a_history_page_is_the_tail_and_its_cursor_fetches_the_page_before() {
        let manager = SessionManager::new();
        let session = manager.create_session("t".into()).await;
        manager.add_message(&session.id, Message::System("sys".into())).await.unwrap();
        for i in 0..6 {
            manager.add_message(&session.id, Message::User(format!("m{i}").into())).await.unwrap();
        }
        let text = |page: &HistoryPage| -> Vec<String> {
            page.messages
                .iter()
                .map(|m| match m {
                    Message::User(u) => u.content.clone(),
                    _ => "sys".into(),
                })
                .collect()
        };

        let newest = manager.history_page(&session.id, HistoryRange::Newest, 2).await.unwrap();
        assert_eq!(text(&newest), ["m4", "m5"]);
        assert_eq!(newest.total, 7);
        assert!(newest.window.has_more);

        let cursor = newest.window.cursor.clone().unwrap();
        let older =
            manager.history_page(&session.id, HistoryRange::Before(&cursor), 3).await.unwrap();
        assert_eq!(text(&older), ["m1", "m2", "m3"]);
        assert!(older.window.has_more);

        // A message arriving in between does not move the page a cursor names.
        manager.add_message(&session.id, Message::User("late".into())).await.unwrap();
        let again =
            manager.history_page(&session.id, HistoryRange::Before(&cursor), 3).await.unwrap();
        assert_eq!(text(&again), ["m1", "m2", "m3"]);

        let oldest = older.window.cursor.clone().unwrap();
        let first =
            manager.history_page(&session.id, HistoryRange::Before(&oldest), 50).await.unwrap();
        assert_eq!(text(&first), ["sys", "m0"]);
        assert!(!first.window.has_more);

        let all =
            manager.history_page(&session.id, HistoryRange::Newest, usize::MAX).await.unwrap();
        assert_eq!(all.messages.len(), 8);
        assert!(!all.window.has_more);
    }

    #[tokio::test]
    async fn loading_again_reaches_back_to_what_was_shown_however_much_was_added() {
        let manager = SessionManager::new();
        let session = manager.create_session("t".into()).await;
        for i in 0..8 {
            manager.add_message(&session.id, Message::User(format!("m{i}").into())).await.unwrap();
        }
        // The client was showing m4..m7.
        let shown = manager.history_page(&session.id, HistoryRange::Newest, 4).await.unwrap();
        let oldest_shown = shown.window.cursor.unwrap();
        for i in 8..20 {
            manager.add_message(&session.id, Message::User(format!("m{i}").into())).await.unwrap();
        }
        let reloaded = manager
            .history_page(&session.id, HistoryRange::NewestSince(&oldest_shown), 4)
            .await
            .unwrap();
        assert_eq!(reloaded.messages.len(), 16, "m4..m19: nothing it had shown is dropped");
        assert_eq!(reloaded.window.start, 4);
        assert!(reloaded.window.has_more);
    }

    #[tokio::test]
    async fn loading_tells_restored_from_already_there_from_missing() {
        let dir = tempfile::tempdir().unwrap();
        let id = saved_session(dir.path(), "three", 2).await;
        let manager = SessionManager::with_persistence(dir.path().to_path_buf(), "p".into());
        assert_eq!(manager.load_session(&id).await, LoadOutcome::Restored);
        assert_eq!(manager.load_session(&id).await, LoadOutcome::AlreadyLoaded);
        assert_eq!(manager.load_session(&SessionId("absent".into())).await, LoadOutcome::NotFound);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn of_many_callers_loading_one_session_exactly_one_restores_it() {
        let dir = tempfile::tempdir().unwrap();
        let id = saved_session(dir.path(), "once", 30).await;
        let manager = SessionManager::with_persistence(dir.path().to_path_buf(), "p".into());
        let callers: Vec<_> = (0..16)
            .map(|_| {
                let (manager, id) = (manager.clone(), id.clone());
                tokio::spawn(async move { manager.load_session(&id).await })
            })
            .collect();
        let mut outcomes = Vec::new();
        for caller in callers {
            outcomes.push(caller.await.unwrap());
        }
        assert_eq!(outcomes.iter().filter(|o| **o == LoadOutcome::Restored).count(), 1);
        assert!(!outcomes.contains(&LoadOutcome::NotFound), "nobody is told it is missing");
    }

    #[tokio::test]
    async fn a_history_cursor_outlives_compaction_or_is_reported_gone() {
        let manager = SessionManager::new();
        let session = manager.create_session("t".into()).await;
        for i in 0..6 {
            manager.add_message(&session.id, Message::User(format!("m{i}").into())).await.unwrap();
        }
        let cursor_of = |limit| {
            let (manager, id) = (manager.clone(), session.id.clone());
            async move {
                let page = manager.history_page(&id, HistoryRange::Newest, limit).await.unwrap();
                page.window.cursor.unwrap()
            }
        };
        let (kept, folded) = (cursor_of(2).await, cursor_of(5).await);

        // Compaction: m0..m3 become one summary, and every timestamp is rewritten.
        let compacted: Vec<Message> = vec!["summary", "m4", "m5"]
            .into_iter()
            .map(|t| Message::User(t.to_string().into()))
            .collect();
        assert!(manager.apply_compaction(&session.id, 6, compacted, vec![true; 3]).await.unwrap());

        let page =
            manager.history_page(&session.id, HistoryRange::Before(&kept), 10).await.unwrap();
        assert_eq!(page.messages.len(), 1, "only the summary precedes the message it names");
        let gone = manager.history_page(&session.id, HistoryRange::Before(&folded), 10).await;
        assert!(matches!(gone, Err(CoreError::HistoryCursorNotFound)));
        // Loading again from a message that is gone falls back to the newest page.
        let again =
            manager.history_page(&session.id, HistoryRange::NewestSince(&folded), 1).await.unwrap();
        assert_eq!(again.messages.len(), 1);
        let unknown =
            manager.history_page(&SessionId("absent".into()), HistoryRange::Newest, 1).await;
        assert!(matches!(unknown, Err(CoreError::SessionNotFound(_))));
    }

    #[tokio::test]
    async fn a_brief_reports_what_a_full_copy_would_without_the_history() {
        let manager = SessionManager::new();
        let session = manager
            .create_session_for_cwd("named".into(), std::path::PathBuf::from("/work/here"))
            .await;
        manager.add_message(&session.id, Message::User("hi".into())).await.unwrap();
        manager
            .add_message(&session.id, Message::Assistant("hello".to_string().into()))
            .await
            .unwrap();
        manager.add_token_usage(&session.id, 10, 5, 2, 1).await;

        let brief = manager.session_brief(&session.id).await.unwrap();
        let full = manager.get_session(&session.id).await.unwrap();
        assert_eq!(brief.name, full.name);
        assert_eq!(brief.created_at, full.created_at);
        assert_eq!(brief.cwd, full.cwd);
        assert_eq!(brief.parent_id, full.parent_id);
        assert_eq!(brief.message_count, full.messages.len());
        assert_eq!(brief.last_context_tokens, full.last_context_tokens);
        assert_eq!(brief.token_usage.total_tokens, full.token_usage.total_tokens);
        assert_eq!(brief.last_user_message_at, Some(full.message_times[0]));
        assert_eq!(brief.last_activity_at, full.message_times.last().copied());
        assert!(brief.workflow.is_none());
        assert!(matches!(
            manager.session_brief(&SessionId("absent".into())).await,
            Err(CoreError::SessionNotFound(_))
        ));
    }

    #[tokio::test]
    async fn nested_trajectory_is_read_through_the_manager() {
        let dir = tempfile::tempdir().unwrap();
        let manager = SessionManager::with_persistence(dir.path().to_path_buf(), "p".into());
        let session = manager.create_session("t".into()).await;
        let event = |parent: Option<&str>| TrajectoryEvent::ToolUse {
            timestamp: "t".into(),
            tool_name: "file_read".into(),
            arguments: serde_json::json!({}),
            tool_call_id: Some("c".into()),
            parent_tool_call_id: parent.map(str::to_string),
        };
        manager.record_event(&session.id, event(None)).await.unwrap();
        manager.record_event(&session.id, event(Some("script"))).await.unwrap();
        assert_eq!(manager.load_nested_trajectory(&session.id).await.len(), 1);
        assert_eq!(manager.load_trajectory(&session.id).await.len(), 2);
        assert!(manager.load_nested_trajectory(&SessionId("absent".into())).await.is_empty());
    }

    #[tokio::test]
    async fn nudges_per_condition_coexist_replace_and_clear() {
        let m = SessionManager::new();
        let s = m.create_session("t".to_string()).await;
        let plan = NudgeConfig {
            condition: NudgeCondition::PlanNotEmpty,
            prompt: "keep going".to_string(),
            timeout_secs: Some(60),
        };
        let rate = NudgeConfig {
            condition: NudgeCondition::RateLimited,
            prompt: "retry".to_string(),
            timeout_secs: None,
        };
        m.set_nudge(&s.id, plan.clone()).await;
        m.set_nudge(&s.id, rate.clone()).await;

        // Both conditions hold their own config at the same time.
        assert_eq!(m.get_nudge(&s.id, NudgeCondition::PlanNotEmpty).await, Some(plan));
        assert_eq!(m.get_nudge(&s.id, NudgeCondition::RateLimited).await, Some(rate.clone()));
        assert_eq!(m.get_nudges(&s.id).await.len(), 2);

        // Re-setting one condition replaces only that condition's config.
        let plan2 = NudgeConfig {
            condition: NudgeCondition::PlanNotEmpty,
            prompt: "new prompt".to_string(),
            timeout_secs: None,
        };
        m.set_nudge(&s.id, plan2.clone()).await;
        assert_eq!(m.get_nudge(&s.id, NudgeCondition::PlanNotEmpty).await, Some(plan2));
        assert_eq!(m.get_nudge(&s.id, NudgeCondition::RateLimited).await, Some(rate));
        assert_eq!(m.get_nudges(&s.id).await.len(), 2);

        // `/nudge off` clears every condition at once.
        m.clear_nudges(&s.id).await;
        assert_eq!(m.get_nudge(&s.id, NudgeCondition::PlanNotEmpty).await, None);
        assert_eq!(m.get_nudge(&s.id, NudgeCondition::RateLimited).await, None);
        assert!(m.get_nudges(&s.id).await.is_empty());
    }

    #[tokio::test]
    async fn add_message_defaults_compactable_true_and_set_toggles() {
        let m = SessionManager::new();
        let s = m.create_session("t".to_string()).await;
        m.add_message(&s.id, Message::User(UserMessage::new("a"))).await.unwrap();
        m.add_message(&s.id, Message::User(UserMessage::new("b"))).await.unwrap();
        assert_eq!(m.message_count(&s.id).await.unwrap(), 2);
        let prevs = m.recent_previews(&s.id, 10, None).await.unwrap();
        assert!(prevs.iter().all(|p| p.compactable));
        assert_eq!(prevs[0].index, 0);
        m.set_message_compactable(&s.id, 1, false).await.unwrap();
        let prevs = m.recent_previews(&s.id, 10, None).await.unwrap();
        assert!(!prevs[1].compactable);
    }

    #[tokio::test]
    async fn recent_previews_before_timestamp_filters_and_takes_last_n() {
        let m = SessionManager::new();
        let s = m.create_session("t".to_string()).await;
        m.add_message(&s.id, Message::User(UserMessage::new("old"))).await.unwrap();
        let cutoff = chrono::Utc::now();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        m.add_message(&s.id, Message::User(UserMessage::new("new"))).await.unwrap();
        // With `before = cutoff`, only the first message qualifies.
        let prevs = m.recent_previews(&s.id, 10, Some(cutoff)).await.unwrap();
        assert_eq!(prevs.len(), 1);
        assert_eq!(prevs[0].index, 0);
    }

    #[tokio::test]
    async fn set_message_compactable_out_of_range_errors() {
        let m = SessionManager::new();
        let s = m.create_session("t".to_string()).await;
        m.add_message(&s.id, Message::User(UserMessage::new("a"))).await.unwrap();
        assert!(matches!(
            m.set_message_compactable(&s.id, 5, false).await,
            Err(CoreError::MessageIndexOutOfRange(5))
        ));
    }

    #[tokio::test]
    async fn recent_previews_truncates_to_64_chars_and_returns_last_n() {
        let m = SessionManager::new();
        let s = m.create_session("t".to_string()).await;
        for i in 0..5 {
            m.add_message(
                &s.id,
                Message::User(UserMessage::new(format!("msg{i} {}", "x".repeat(100)))),
            )
            .await
            .unwrap();
        }
        let prevs = m.recent_previews(&s.id, 2, None).await.unwrap();
        assert_eq!(prevs.len(), 2);
        assert_eq!(prevs[0].index, 3);
        assert!(prevs[0].preview.chars().count() <= 64);
    }

    #[tokio::test]
    async fn replace_messages_swaps_history() {
        use aisdk::core::messages::{Message, UserMessage};
        let mgr = SessionManager::new();
        let session = mgr.create_session("t".to_string()).await;
        let id = session.id;
        mgr.add_message(&id, Message::User(UserMessage::new("a"))).await.unwrap();
        mgr.add_message(&id, Message::User(UserMessage::new("b"))).await.unwrap();

        mgr.replace_messages(&id, vec![Message::User(UserMessage::new("only"))]).await.unwrap();

        let msgs = mgr.get_messages(&id).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], Message::User(u) if u.content == "only"));
    }

    #[tokio::test]
    async fn replace_messages_unknown_session_errors() {
        let mgr = SessionManager::new();
        let missing = SessionId("nope".to_string());
        assert!(mgr.replace_messages(&missing, vec![]).await.is_err());
    }

    #[tokio::test]
    async fn apply_compaction_fast_path_when_nothing_appended_concurrently() {
        use aisdk::core::messages::{Message, UserMessage};
        let mgr = SessionManager::new();
        let session = mgr.create_session("t".to_string()).await;
        let id = session.id;
        mgr.add_message(&id, Message::User(UserMessage::new("a"))).await.unwrap();
        mgr.add_message(&id, Message::User(UserMessage::new("b"))).await.unwrap();
        let snapshot_len = mgr.get_messages(&id).await.unwrap().len();

        let applied = mgr
            .apply_compaction(
                &id,
                snapshot_len,
                vec![Message::User(UserMessage::new("summary"))],
                vec![true],
            )
            .await
            .unwrap();
        assert!(applied);

        let msgs = mgr.get_messages(&id).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], Message::User(u) if u.content == "summary"));
    }

    #[tokio::test]
    async fn apply_compaction_preserves_messages_appended_during_summarization() {
        use aisdk::core::messages::{Message, UserMessage};
        let mgr = SessionManager::new();
        let session = mgr.create_session("t".to_string()).await;
        let id = session.id;
        mgr.add_message(&id, Message::User(UserMessage::new("a"))).await.unwrap();
        mgr.add_message(&id, Message::User(UserMessage::new("b"))).await.unwrap();
        let snapshot_len = mgr.get_messages(&id).await.unwrap().len();

        // Simulates a message appended concurrently while the plan built
        // from `snapshot_len` was being summarized (e.g. a web_crawl
        // completion, or a message added by another turn).
        mgr.add_message(&id, Message::User(UserMessage::new("concurrent"))).await.unwrap();

        let applied = mgr
            .apply_compaction(
                &id,
                snapshot_len,
                vec![Message::User(UserMessage::new("summary"))],
                vec![true],
            )
            .await
            .unwrap();
        assert!(applied);

        // The concurrently-appended message survives, ordered after the
        // compaction's own result rather than being silently dropped.
        let msgs = mgr.get_messages(&id).await.unwrap();
        assert_eq!(msgs.len(), 2);
        assert!(matches!(&msgs[0], Message::User(u) if u.content == "summary"));
        assert!(matches!(&msgs[1], Message::User(u) if u.content == "concurrent"));
    }

    #[tokio::test]
    async fn apply_compaction_abandons_when_a_concurrent_compaction_already_shrank_history() {
        use aisdk::core::messages::{Message, UserMessage};
        let mgr = SessionManager::new();
        let session = mgr.create_session("t".to_string()).await;
        let id = session.id;
        mgr.add_message(&id, Message::User(UserMessage::new("a"))).await.unwrap();
        mgr.add_message(&id, Message::User(UserMessage::new("b"))).await.unwrap();
        mgr.add_message(&id, Message::User(UserMessage::new("c"))).await.unwrap();
        let snapshot_len = mgr.get_messages(&id).await.unwrap().len();

        // A second, faster compaction already replaced history with a
        // shorter result before this one's plan is applied.
        mgr.replace_messages(&id, vec![Message::User(UserMessage::new("other summary"))])
            .await
            .unwrap();

        let applied = mgr
            .apply_compaction(
                &id,
                snapshot_len,
                vec![Message::User(UserMessage::new("stale summary"))],
                vec![true],
            )
            .await
            .unwrap();
        assert!(!applied);

        // The other compaction's result is untouched -- this stale one was
        // dropped rather than re-summarizing on top of it.
        let msgs = mgr.get_messages(&id).await.unwrap();
        assert_eq!(msgs.len(), 1);
        assert!(matches!(&msgs[0], Message::User(u) if u.content == "other summary"));
    }

    #[tokio::test]
    async fn turn_guard_returns_the_same_lock_for_repeated_calls() {
        let mgr = SessionManager::new();
        let session = mgr.create_session("t".to_string()).await;
        let a = mgr.turn_guard(&session.id).await;
        let b = mgr.turn_guard(&session.id).await;
        assert!(Arc::ptr_eq(&a, &b));
    }

    #[tokio::test]
    async fn turn_guard_serializes_concurrent_holders() {
        let mgr = SessionManager::new();
        let session = mgr.create_session("t".to_string()).await;
        let lock = mgr.turn_guard(&session.id).await;

        let guard = lock.lock().await;
        assert!(lock.try_lock().is_err(), "a second acquire must not succeed while held");
        drop(guard);
        assert!(lock.try_lock().is_ok(), "the lock is free once released");
    }

    #[tokio::test]
    async fn test_session_manager_new() {
        let manager = SessionManager::new();
        assert_eq!(manager.session_count().await, 0);
    }

    #[tokio::test]
    async fn test_create_session() {
        let manager = SessionManager::new();
        let session = manager.create_session("Test Session".to_string()).await;

        assert_eq!(session.name, "Test Session");
        assert!(!session.id.0.is_empty());
        assert!(session.created_at > 0);
        assert_eq!(manager.session_count().await, 1);
    }

    #[tokio::test]
    async fn test_create_session_with_workflow() {
        let manager = SessionManager::new();
        let yaml = r#"
name: test_loop
description: test
globals:
  max_tool_iterations: 5
steps:
  - id: init
    type: initialize
    config:
      goal: "test"
    transitions:
      - condition: on_complete
        next: end
"#;
        let workflow = WorkflowDefinition::from_yaml(yaml).unwrap();

        let session =
            manager.create_session_with_workflow("Test With Loop".to_string(), workflow).await;

        assert_eq!(session.name, "Test With Loop");
        assert!(session.workflow.is_some());
        assert_eq!(session.workflow.unwrap().name, "test_loop");
    }

    #[tokio::test]
    async fn test_get_session() {
        let manager = SessionManager::new();
        let created = manager.create_session("Get Test".to_string()).await;

        let retrieved = manager.get_session(&created.id).await.unwrap();
        assert_eq!(retrieved.id.0, created.id.0);
        assert_eq!(retrieved.name, "Get Test");
    }

    #[tokio::test]
    async fn test_get_session_not_found() {
        let manager = SessionManager::new();
        let fake_id = SessionId("nonexistent".to_string());

        let result = manager.get_session(&fake_id).await;
        assert!(matches!(result, Err(CoreError::SessionNotFound(_))));
    }

    #[tokio::test]
    async fn test_list_sessions() {
        let manager = SessionManager::new();
        manager.create_session("Session 1".to_string()).await;
        manager.create_session("Session 2".to_string()).await;

        let sessions = manager.list_sessions().await;
        assert_eq!(sessions.len(), 2);

        let names: Vec<&str> = sessions.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"Session 1"));
        assert!(names.contains(&"Session 2"));
    }

    #[tokio::test]
    async fn test_list_sessions_empty() {
        let manager = SessionManager::new();
        let sessions = manager.list_sessions().await;
        assert!(sessions.is_empty());
    }

    #[tokio::test]
    async fn test_delete_session() {
        let manager = SessionManager::new();
        let session = manager.create_session("To Delete".to_string()).await;

        assert_eq!(manager.session_count().await, 1);
        manager.delete_session(&session.id).await.unwrap();
        assert_eq!(manager.session_count().await, 0);

        let result = manager.get_session(&session.id).await;
        assert!(matches!(result, Err(CoreError::SessionNotFound(_))));
    }

    #[tokio::test]
    async fn test_delete_session_not_found() {
        let manager = SessionManager::new();
        let fake_id = SessionId("nonexistent".to_string());

        let result = manager.delete_session(&fake_id).await;
        assert!(matches!(result, Err(CoreError::SessionNotFound(_))));
    }

    #[tokio::test]
    async fn test_session_exists() {
        let manager = SessionManager::new();
        let session = manager.create_session("Exists Test".to_string()).await;
        let fake_id = SessionId("fake".to_string());

        assert!(manager.session_exists(&session.id).await);
        assert!(!manager.session_exists(&fake_id).await);
    }

    #[tokio::test]
    async fn test_session_manager_clone() {
        let manager = SessionManager::new();
        manager.create_session("Clone Test".to_string()).await;

        let cloned = manager.clone();
        assert_eq!(cloned.session_count().await, 1);
    }

    #[tokio::test]
    async fn test_session_manager_default() {
        let manager = SessionManager::default();
        assert_eq!(manager.session_count().await, 0);
    }

    #[test]
    fn test_session_new() {
        let session = Session::new("Manual Session".to_string());
        assert_eq!(session.name, "Manual Session");
        assert!(!session.id.0.is_empty());
        assert!(session.workflow.is_none());
    }

    #[test]
    fn test_session_with_workflow() {
        let yaml = r#"
name: test_loop
description: test
globals:
  max_tool_iterations: 5
steps:
  - id: init
    type: initialize
    config:
      goal: "test"
    transitions:
      - condition: on_complete
        next: end
"#;
        let workflow = WorkflowDefinition::from_yaml(yaml).unwrap();
        let session = Session::new("With Loop".to_string()).with_workflow(workflow);

        assert!(session.workflow.is_some());
    }

    #[tokio::test]
    async fn test_session_count() {
        let manager = SessionManager::new();
        assert_eq!(manager.session_count().await, 0);

        manager.create_session("Session 1".to_string()).await;
        assert_eq!(manager.session_count().await, 1);

        manager.create_session("Session 2".to_string()).await;
        assert_eq!(manager.session_count().await, 2);
    }

    // ============================================================================
    // Persistence tests
    // ============================================================================

    #[tokio::test]
    async fn test_session_manager_with_persistence_creates_directories() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        assert!(manager.has_persistence());

        let session = manager.create_session("Persistent Session".to_string()).await;

        let session_dir = dir.path().join("sessions").join("test-project").join(&session.id.0);
        assert!(session_dir.exists());
        assert!(session_dir.join("metadata.json").exists());
    }

    #[tokio::test]
    async fn test_session_outputs_dir() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());
        let session = manager.create_session("Outputs".to_string()).await;
        let outputs = manager.session_outputs_dir(&session.id).await.expect("persisted session");
        assert_eq!(
            outputs,
            dir.path().join("sessions").join("test-project").join(&session.id.0).join("outputs")
        );

        let ephemeral = SessionManager::new();
        let session = ephemeral.create_session("Ephemeral".to_string()).await;
        assert!(ephemeral.session_outputs_dir(&session.id).await.is_none());
    }

    #[tokio::test]
    async fn test_record_event_with_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session = manager.create_session("Event Test".to_string()).await;

        manager
            .record_event(
                &session.id,
                TrajectoryEvent::User {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    content: "Hello, drift!".to_string(),
                },
            )
            .await
            .unwrap();

        let session_dir = dir.path().join("sessions").join("test-project").join(&session.id.0);
        let trajectory_path = session_dir.join("trajectory.jsonl");
        assert!(trajectory_path.exists());

        let contents = std::fs::read_to_string(&trajectory_path).unwrap();
        assert!(contents.contains("Hello, drift!"));
    }

    #[tokio::test]
    async fn record_io_request_logs_only_appended_tail() {
        use crate::persistence::ProviderIoEvent;
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());
        let session = manager.create_session("Io Incremental".to_string()).await;

        let msg = |c: &str| serde_json::json!({ "role": "user", "content": c });

        // First request: 2 messages, all logged (base_count 0).
        manager.record_io_request(&session.id, vec![msg("a"), msg("b")]).await.unwrap();
        // Second request: same prefix + 1 new message; only the tail is logged.
        manager.record_io_request(&session.id, vec![msg("a"), msg("b"), msg("c")]).await.unwrap();
        // Third request: compaction rewrote the head — prefix diverges at 0.
        manager.record_io_request(&session.id, vec![msg("summary"), msg("c")]).await.unwrap();

        let io_path =
            dir.path().join("sessions").join("test-project").join(&session.id.0).join("io.jsonl");
        let content = std::fs::read_to_string(&io_path).unwrap();
        let events: Vec<ProviderIoEvent> =
            content.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(events.len(), 3);

        match &events[0] {
            ProviderIoEvent::Request { message_count, base_count, messages, .. } => {
                assert_eq!(*message_count, 2);
                assert_eq!(*base_count, 0);
                assert_eq!(messages.as_array().unwrap().len(), 2);
            }
            other => panic!("expected Request, got {other:?}"),
        }
        match &events[1] {
            ProviderIoEvent::Request { message_count, base_count, messages, .. } => {
                assert_eq!(*message_count, 3);
                assert_eq!(*base_count, 2);
                let tail = messages.as_array().unwrap();
                assert_eq!(tail.len(), 1);
                assert_eq!(tail[0], msg("c"));
            }
            other => panic!("expected Request, got {other:?}"),
        }
        match &events[2] {
            ProviderIoEvent::Request { message_count, base_count, messages, .. } => {
                assert_eq!(*message_count, 2);
                assert_eq!(*base_count, 0);
                assert_eq!(messages.as_array().unwrap().len(), 2);
            }
            other => panic!("expected Request, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn record_io_stream_chunk_appends_to_io_jsonl() {
        use crate::persistence::ProviderIoEvent;
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());
        let session = manager.create_session("Stream Chunk Test".to_string()).await;

        // Simulate a multi-chunk streaming turn: reasoning → text → final.
        manager
            .record_io_stream_chunk(&session.id, 1, "reasoning_delta", "Let me think")
            .await
            .unwrap();
        manager
            .record_io_stream_chunk(&session.id, 2, "reasoning_delta", " about this...")
            .await
            .unwrap();
        manager.record_io_stream_chunk(&session.id, 3, "text_delta", "The").await.unwrap();
        manager
            .record_io_stream_chunk(&session.id, 4, "text_delta", " answer is 42.")
            .await
            .unwrap();

        // Log the final assembled result.
        manager
            .record_io_event(
                &session.id,
                ProviderIoEvent::StreamFinal {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    text: "The answer is 42.".to_string(),
                    reasoning_content: Some("Let me think about this...".to_string()),
                },
            )
            .await
            .unwrap();

        let io_path =
            dir.path().join("sessions").join("test-project").join(&session.id.0).join("io.jsonl");
        assert!(io_path.exists());
        let content = std::fs::read_to_string(&io_path).unwrap();
        let events: Vec<ProviderIoEvent> =
            content.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(events.len(), 5);

        // Verify stream chunks are in order with correct seq numbers.
        let chunks: Vec<&ProviderIoEvent> =
            events.iter().filter(|e| matches!(e, ProviderIoEvent::StreamChunk { .. })).collect();
        assert_eq!(chunks.len(), 4);

        let expected: Vec<(u64, &str, &str)> = vec![
            (1, "reasoning_delta", "Let me think"),
            (2, "reasoning_delta", " about this..."),
            (3, "text_delta", "The"),
            (4, "text_delta", " answer is 42."),
        ];
        for (i, (seq, d_type, content)) in expected.iter().enumerate() {
            match chunks[i] {
                ProviderIoEvent::StreamChunk { seq: s, delta_type: dt, content: c, .. } => {
                    assert_eq!(*s, *seq, "chunk {} seq mismatch", i);
                    assert_eq!(dt.as_str(), *d_type, "chunk {} delta_type mismatch", i);
                    assert_eq!(c.as_str(), *content, "chunk {} content mismatch", i);
                }
                other => panic!("expected StreamChunk at index {i}, got {other:?}"),
            }
        }

        // Verify StreamFinal is the last event.
        match events.last().unwrap() {
            ProviderIoEvent::StreamFinal { text, reasoning_content, .. } => {
                assert_eq!(text, "The answer is 42.");
                assert_eq!(reasoning_content.as_deref(), Some("Let me think about this..."));
            }
            other => panic!("expected StreamFinal as last event, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn record_io_stream_chunk_without_persistence_silently_succeeds() {
        let manager = SessionManager::new();
        let session = manager.create_session("No Persist Stream".to_string()).await;

        // Should not panic or error when persistence is not configured.
        let result = manager.record_io_stream_chunk(&session.id, 1, "text_delta", "hello").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_record_event_without_persistence_silently_succeeds() {
        let manager = SessionManager::new();
        let session = manager.create_session("No Persist".to_string()).await;

        let result = manager
            .record_event(
                &session.id,
                TrajectoryEvent::Assistant {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    content: "response".to_string(),
                    reasoning_content: None,
                },
            )
            .await;
        // Should succeed even without persistence (no-op for store)
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_add_and_get_messages() {
        let manager = SessionManager::new();
        let session = manager.create_session("Messages Test".to_string()).await;

        manager.add_message(&session.id, Message::User("Hello".to_string().into())).await.unwrap();
        manager
            .add_message(&session.id, Message::Assistant("Hi there!".to_string().into()))
            .await
            .unwrap();

        let messages = manager.get_messages(&session.id).await.unwrap();
        assert_eq!(messages.len(), 2);
    }

    #[tokio::test]
    async fn test_switch_system_prompt_replaces_leading_system_messages() {
        let manager = SessionManager::new();
        let session = manager.create_session("Switch Prompt Test".to_string()).await;

        manager.add_message(&session.id, Message::System("old prompt".into())).await.unwrap();
        manager.add_message(&session.id, Message::User("hello".to_string().into())).await.unwrap();
        manager
            .add_message(&session.id, Message::Assistant("hi".to_string().into()))
            .await
            .unwrap();

        manager.switch_system_prompt(&session.id, "new prompt").await.unwrap();

        let messages = manager.get_messages(&session.id).await.unwrap();
        assert_eq!(messages.len(), 3);
        match &messages[0] {
            Message::System(s) => assert_eq!(s.content, "new prompt"),
            other => panic!("expected System message, got {other:?}"),
        }
        assert!(matches!(&messages[1], Message::User(_)));
        assert!(matches!(&messages[2], Message::Assistant(_)));

        let compactable = manager.get_compactable_flags(&session.id).await.unwrap();
        assert_eq!(compactable.len(), 3);
        assert!(compactable[0], "new system message should be compactable");
    }

    #[tokio::test]
    async fn test_switch_system_prompt_errors_on_unknown_session() {
        let manager = SessionManager::new();
        let unknown = SessionId("does-not-exist".to_string());
        let result = manager.switch_system_prompt(&unknown, "new prompt").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_update_session_status() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session = manager.create_session("Status Test".to_string()).await;

        manager.update_session_status(&session.id, SessionStatus::Completed).await.unwrap();

        let session_dir = dir.path().join("sessions").join("test-project").join(&session.id.0);
        let metadata_path = session_dir.join("metadata.json");
        let content = std::fs::read_to_string(&metadata_path).unwrap();
        assert!(content.contains("Completed"));
    }

    #[tokio::test]
    async fn test_set_session_model() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session = manager.create_session("Model Test".to_string()).await;

        manager.set_session_model(&session.id, "gpt-4o".to_string()).await.unwrap();

        let session_dir = dir.path().join("sessions").join("test-project").join(&session.id.0);
        let metadata_path = session_dir.join("metadata.json");
        let content = std::fs::read_to_string(&metadata_path).unwrap();
        assert!(content.contains("gpt-4o"));
    }

    #[tokio::test]
    async fn test_set_session_mode() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session = manager.create_session("Mode Test".to_string()).await;

        manager.set_session_mode(&session.id, "architect".to_string()).await.unwrap();

        let session_dir = dir.path().join("sessions").join("test-project").join(&session.id.0);
        let metadata_path = session_dir.join("metadata.json");
        let content = std::fs::read_to_string(&metadata_path).unwrap();
        assert!(content.contains("architect"));
    }

    // ========================================================================
    // Per-session cwd tests: cwd is set exactly once, at session/new
    // (`set_session_cwd`), never on load/resume -- so the session's on-disk
    // storage path (derived from the creation-time project directory) never
    // desyncs from what its `cwd` claims across a restart.
    // ========================================================================

    #[tokio::test]
    async fn test_set_session_cwd_updates_in_memory_session() {
        let manager = SessionManager::new();
        let session = manager.create_session("Cwd Test".to_string()).await;
        assert_eq!(session.cwd, None, "a freshly created session has no cwd yet");

        manager
            .set_session_cwd(&session.id, std::path::PathBuf::from("/tmp/project-a"))
            .await
            .unwrap();

        let updated = manager.get_session(&session.id).await.unwrap();
        assert_eq!(updated.cwd, Some(std::path::PathBuf::from("/tmp/project-a")));
    }

    #[tokio::test]
    async fn test_two_sessions_in_one_manager_keep_independent_cwds() {
        // Two sessions coexisting in the same resident drift process (same
        // SessionManager) must never share one cwd.
        let manager = SessionManager::new();
        let session_a = manager.create_session("Session A".to_string()).await;
        let session_b = manager.create_session("Session B".to_string()).await;

        manager
            .set_session_cwd(&session_a.id, std::path::PathBuf::from("/tmp/project-a"))
            .await
            .unwrap();
        manager
            .set_session_cwd(&session_b.id, std::path::PathBuf::from("/tmp/project-b"))
            .await
            .unwrap();

        let a = manager.get_session(&session_a.id).await.unwrap();
        let b = manager.get_session(&session_b.id).await.unwrap();
        assert_eq!(a.cwd, Some(std::path::PathBuf::from("/tmp/project-a")));
        assert_eq!(b.cwd, Some(std::path::PathBuf::from("/tmp/project-b")));
        assert_ne!(a.cwd, b.cwd, "each session's cwd is independent of the other's");
    }

    #[tokio::test]
    async fn test_set_session_cwd_without_persistence() {
        let manager = SessionManager::new();
        let session = manager.create_session("No Persist Cwd".to_string()).await;
        let result = manager.set_session_cwd(&session.id, std::path::PathBuf::from("/tmp/x")).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_session_cwd_unknown_session_errors() {
        let manager = SessionManager::new();
        let result = manager
            .set_session_cwd(
                &SessionId("no-such-session".to_string()),
                std::path::PathBuf::from("/tmp"),
            )
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_set_session_cwd_persists_to_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session =
            manager.create_session_with_id("cwd-persist-test", "Cwd Persist".to_string()).await;
        manager
            .set_session_cwd(&session.id, std::path::PathBuf::from("/tmp/persisted-cwd"))
            .await
            .unwrap();

        let session_dir = dir.path().join("sessions").join("test-project").join(&session.id.0);
        let metadata_path = session_dir.join("metadata.json");
        let content = std::fs::read_to_string(&metadata_path).unwrap();
        assert!(content.contains("/tmp/persisted-cwd"));
    }

    #[tokio::test]
    async fn test_restore_session_recovers_the_creation_time_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = SessionId("cwd-restore-test".to_string());

        // Simulate a session persisted previously (as session/new would
        // have done), with its cwd set exactly once at creation.
        {
            let manager = SessionManager::with_persistence(
                dir.path().to_path_buf(),
                "cwd-restore-project".to_string(),
            );
            manager.create_session_with_id(&session_id.0, "Cwd Restore".to_string()).await;
            manager
                .set_session_cwd(&session_id, std::path::PathBuf::from("/tmp/original-project"))
                .await
                .unwrap();
        }

        // Restore in a brand-new SessionManager (simulates a process restart).
        let manager = SessionManager::with_persistence(
            dir.path().to_path_buf(),
            "cwd-restore-project".to_string(),
        );
        let restored = manager.restore_session(&session_id).await;
        assert!(restored.is_some());
        assert_eq!(
            restored.unwrap().cwd,
            Some(std::path::PathBuf::from("/tmp/original-project")),
            "a restored session must recover its own creation-time cwd, unchanged"
        );
    }

    #[tokio::test]
    async fn test_restore_session_without_a_persisted_cwd_has_none() {
        // A session persisted before per-session cwd tracking existed (or
        // one that simply never had `set_session_cwd` called) must restore
        // with `cwd: None`, not a bogus/zeroed path -- the caller then
        // falls back to the process cwd, exactly the pre-existing behavior.
        let dir = tempfile::tempdir().unwrap();
        let session_id = SessionId("no-cwd-restore-test".to_string());
        {
            let manager = SessionManager::with_persistence(
                dir.path().to_path_buf(),
                "no-cwd-project".to_string(),
            );
            manager.create_session_with_id(&session_id.0, "No Cwd".to_string()).await;
        }
        let manager = SessionManager::with_persistence(
            dir.path().to_path_buf(),
            "no-cwd-project".to_string(),
        );
        let restored = manager.restore_session(&session_id).await;
        assert_eq!(restored.unwrap().cwd, None);
    }

    #[tokio::test]
    async fn test_set_session_config_option() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session = manager.create_session("Config Test".to_string()).await;

        manager.set_session_config_option(&session.id, "temperature", "0.7").await.unwrap();
        assert_eq!(
            manager.session_config_option(&session.id, "temperature").await.as_deref(),
            Some("0.7")
        );

        let session_dir = dir.path().join("sessions").join("test-project").join(&session.id.0);
        let metadata_path = session_dir.join("metadata.json");
        let content = std::fs::read_to_string(&metadata_path).unwrap();
        assert!(content.contains("temperature"));
        assert!(content.contains("0.7"));
    }

    #[tokio::test]
    async fn test_set_session_title() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session = manager.create_session("ACP Session".to_string()).await;

        manager.set_session_title(&session.id, "Fix the login bug".to_string()).await.unwrap();

        let session_dir = dir.path().join("sessions").join("test-project").join(&session.id.0);
        let metadata_path = session_dir.join("metadata.json");
        let content = std::fs::read_to_string(&metadata_path).unwrap();
        assert!(content.contains("Fix the login bug"));
        // The old placeholder title must actually be replaced, not merely
        // appended alongside it.
        assert!(!content.contains("\"name\":\"ACP Session\""));
    }

    #[tokio::test]
    async fn test_set_session_title_reflected_in_list_persisted_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session =
            manager.create_session_with_id("title-list-test", "ACP Session".to_string()).await;
        manager.set_session_title(&session.id, "Renamed Title".to_string()).await.unwrap();

        let listed = manager.list_persisted_sessions().await.unwrap();
        let entry = listed.iter().find(|m| m.id == "title-list-test").expect("session listed");
        assert_eq!(entry.name, "Renamed Title");
    }

    // ========================================================================
    // delete_persisted_session tests (session/delete)
    // ========================================================================

    #[tokio::test]
    async fn delete_persisted_session_removes_the_session_directory_from_disk() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());
        let session =
            manager.create_session_with_id("delete-disk-test", "Session".to_string()).await;
        manager.add_message(&session.id, Message::User("hi".into())).await.unwrap();

        let session_dir = dir.path().join("sessions").join("test-project").join(&session.id.0);
        assert!(session_dir.exists(), "the session directory must exist before deletion");

        manager.delete_persisted_session(&session.id).await.unwrap();

        assert!(
            !session_dir.exists(),
            "the entire session directory must be removed, not just marked closed"
        );
    }

    #[tokio::test]
    async fn delete_persisted_session_removes_the_in_memory_entry_too() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());
        let session =
            manager.create_session_with_id("delete-mem-test", "Session".to_string()).await;
        assert!(manager.session_exists(&session.id).await);

        manager.delete_persisted_session(&session.id).await.unwrap();

        assert!(!manager.session_exists(&session.id).await);
    }

    #[tokio::test]
    async fn delete_persisted_session_works_for_a_session_known_only_on_disk() {
        // The realistic session/delete scenario: a session known only via
        // session/list (never loaded into memory in this process) must
        // still be deletable -- unlike delete_session, which errors for
        // exactly this case.
        let dir = tempfile::tempdir().unwrap();
        let session_id;
        {
            let manager = SessionManager::with_persistence(
                dir.path().to_path_buf(),
                "test-project".to_string(),
            );
            let session =
                manager.create_session_with_id("disk-only-test", "Session".to_string()).await;
            session_id = session.id.clone();
        } // manager (and its in-memory map) dropped here; only disk state remains.

        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());
        assert!(
            !manager.session_exists(&session_id).await,
            "sanity check: the session must not be in memory in this fresh manager"
        );

        manager.delete_persisted_session(&session_id).await.unwrap();

        let session_dir = dir.path().join("sessions").join("test-project").join(&session_id.0);
        assert!(!session_dir.exists());
    }

    #[tokio::test]
    async fn delete_persisted_session_errors_for_an_unknown_session() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let result =
            manager.delete_persisted_session(&SessionId("no-such-session".to_string())).await;

        assert!(result.is_err());
        // Deleting a nonexistent session must never fabricate its
        // directory as a side effect.
        let session_dir = dir.path().join("sessions").join("test-project").join("no-such-session");
        assert!(!session_dir.exists());
    }

    #[tokio::test]
    async fn delete_persisted_session_without_persistence_errors_for_an_in_memory_only_session() {
        // With no persistence configured, "on disk" can never be true, so
        // the only way to succeed is via the in-memory removal.
        let manager = SessionManager::new();
        let session = manager.create_session("No Persist".to_string()).await;

        manager.delete_persisted_session(&session.id).await.unwrap();
        assert!(!manager.session_exists(&session.id).await);
    }

    #[tokio::test]
    async fn delete_persisted_session_other_sessions_are_unaffected() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());
        let session_a = manager.create_session_with_id("keep-a", "Session A".to_string()).await;
        let session_b = manager.create_session_with_id("delete-b", "Session B".to_string()).await;

        manager.delete_persisted_session(&session_b.id).await.unwrap();

        assert!(manager.session_exists(&session_a.id).await);
        let dir_a = dir.path().join("sessions").join("test-project").join(&session_a.id.0);
        assert!(dir_a.exists(), "an unrelated session's directory must be untouched");
    }

    // ========================================================================
    // list_persisted_session_entries tests (session/list metadata)
    // ========================================================================

    #[tokio::test]
    async fn list_persisted_session_entries_reports_each_sessions_own_cwd() {
        // The bug this fixes: session/list must never report one shared
        // (process-wide) cwd for every session -- each session's own
        // persisted cwd must come through independently.
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session_a = manager.create_session_with_id("cwd-list-a", "Session A".to_string()).await;
        let session_b = manager.create_session_with_id("cwd-list-b", "Session B".to_string()).await;
        manager
            .set_session_cwd(&session_a.id, std::path::PathBuf::from("/tmp/project-a"))
            .await
            .unwrap();
        manager
            .set_session_cwd(&session_b.id, std::path::PathBuf::from("/tmp/project-b"))
            .await
            .unwrap();

        let entries = manager.list_persisted_session_entries().await.unwrap();
        let a = entries.iter().find(|e| e.metadata.id == "cwd-list-a").expect("session a listed");
        let b = entries.iter().find(|e| e.metadata.id == "cwd-list-b").expect("session b listed");
        assert_eq!(a.metadata.cwd.as_deref(), Some("/tmp/project-a"));
        assert_eq!(b.metadata.cwd.as_deref(), Some("/tmp/project-b"));
    }

    #[tokio::test]
    async fn list_persisted_session_entries_reports_message_count_and_last_activity() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session = manager.create_session_with_id("count-test", "Session".to_string()).await;
        manager.add_message(&session.id, Message::User("hi".into())).await.unwrap();
        manager
            .add_message(&session.id, Message::Assistant("hello".to_string().into()))
            .await
            .unwrap();

        let entries = manager.list_persisted_session_entries().await.unwrap();
        let entry = entries.iter().find(|e| e.metadata.id == "count-test").expect("listed");
        assert_eq!(entry.message_count, 2);
        assert!(
            entry.last_activity_at.is_some(),
            "a session with persisted messages must report a last-activity timestamp"
        );
        assert!(
            entry.last_user_message_at.is_some(),
            "a session with a user message must report lastUserMessageAt"
        );
    }

    #[tokio::test]
    async fn list_persisted_session_entries_last_user_message_at_ignores_trailing_non_user_messages()
     {
        // Kept consistent with `AcpServer::build_session_metadata_meta`'s
        // equivalent behavior (session/load, session/resume): the most
        // recent message overall is the assistant's reply, not the user's,
        // so last_user_message_at must still point at the earlier user
        // turn, not the trailing assistant one.
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session = manager.create_session_with_id("trailing-test", "Session".to_string()).await;
        manager.add_message(&session.id, Message::User("question".into())).await.unwrap();
        manager
            .add_message(&session.id, Message::Assistant("answer".to_string().into()))
            .await
            .unwrap();

        let entries = manager.list_persisted_session_entries().await.unwrap();
        let entry = entries.iter().find(|e| e.metadata.id == "trailing-test").expect("listed");
        let session_times = manager.get_session(&session.id).await.unwrap().message_times.clone();

        assert_eq!(
            entry.last_user_message_at.unwrap().to_rfc3339(),
            session_times[0].to_rfc3339(),
            "last_user_message_at must be the user turn's own timestamp, not the assistant's"
        );
    }

    #[tokio::test]
    async fn list_persisted_session_entries_last_activity_advances_after_a_new_message() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session = manager.create_session_with_id("advance-test", "Session".to_string()).await;
        manager.add_message(&session.id, Message::User("first".into())).await.unwrap();
        let first_entries = manager.list_persisted_session_entries().await.unwrap();
        let first_activity = first_entries
            .iter()
            .find(|e| e.metadata.id == "advance-test")
            .unwrap()
            .last_activity_at
            .unwrap();

        // Sleep past filesystem mtime resolution before the second write so
        // the two timestamps are guaranteed distinguishable.
        tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
        manager.add_message(&session.id, Message::User("second".into())).await.unwrap();
        let second_entries = manager.list_persisted_session_entries().await.unwrap();
        let second_activity = second_entries
            .iter()
            .find(|e| e.metadata.id == "advance-test")
            .unwrap()
            .last_activity_at
            .unwrap();

        assert!(
            second_activity > first_activity,
            "last_activity_at must advance after a new message is persisted \
             (first: {first_activity}, second: {second_activity})"
        );
    }

    #[tokio::test]
    async fn list_persisted_session_entries_without_persistence_is_empty() {
        let manager = SessionManager::new();
        let entries = manager.list_persisted_session_entries().await.unwrap();
        assert!(entries.is_empty());
    }

    // ========================================================================
    // list_all_persisted_session_entries tests (session/list with no cwd)
    // ========================================================================

    #[tokio::test]
    async fn list_all_persisted_session_entries_spans_every_project_under_base_dir() {
        let dir = tempfile::tempdir().unwrap();
        let manager_a =
            SessionManager::with_persistence(dir.path().to_path_buf(), "project-a".to_string());
        manager_a.create_session_with_id("session-in-a", "Session A".to_string()).await;
        let manager_b =
            SessionManager::with_persistence(dir.path().to_path_buf(), "project-b".to_string());
        manager_b.create_session_with_id("session-in-b", "Session B".to_string()).await;

        // Either manager, scoped only to its own project, must NOT see the
        // other project's session -- the cross-project scan is a distinct
        // method, not a change to the existing per-project one.
        let a_only = manager_a.list_persisted_session_entries().await.unwrap();
        assert_eq!(a_only.len(), 1);
        assert_eq!(a_only[0].metadata.id, "session-in-a");

        // Calling the cross-project scan from EITHER manager must return
        // BOTH sessions: which manager it's called on only matters for
        // `base_dir`, not which project's sessions come back.
        let all_from_a = manager_a.list_all_persisted_session_entries().await.unwrap();
        let all_from_b = manager_b.list_all_persisted_session_entries().await.unwrap();
        for all in [&all_from_a, &all_from_b] {
            assert_eq!(all.len(), 2, "must include sessions from both projects: {all:?}");
            assert!(all.iter().any(|e| e.metadata.id == "session-in-a"));
            assert!(all.iter().any(|e| e.metadata.id == "session-in-b"));
        }
    }

    #[tokio::test]
    async fn list_all_persisted_session_entries_without_persistence_is_empty() {
        let manager = SessionManager::new();
        let entries = manager.list_all_persisted_session_entries().await.unwrap();
        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn list_all_persisted_session_entries_is_empty_when_nothing_ever_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "project-a".to_string());
        // No session ever created: base_dir/sessions/ doesn't exist yet.
        let entries = manager.list_all_persisted_session_entries().await.unwrap();
        assert!(entries.is_empty());
    }

    #[tokio::test]
    async fn test_set_session_title_without_persistence() {
        let manager = SessionManager::new();
        let session = manager.create_session("No Persist Title".to_string()).await;
        let result = manager.set_session_title(&session.id, "New Title".to_string()).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_session_mode_without_persistence() {
        let manager = SessionManager::new();
        let session = manager.create_session("No Persist Mode".to_string()).await;
        let result = manager.set_session_mode(&session.id, "ask".to_string()).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_session_config_option_without_persistence() {
        let manager = SessionManager::new();
        let session = manager.create_session("No Persist Config".to_string()).await;
        let result = manager.set_session_config_option(&session.id, "max_tokens", "4096").await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_set_session_config_option_persists_across_reload() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let session = manager
            .create_session_with_id("config-save-reload", "Config Save Reload".to_string())
            .await;

        // Set a config option; it should write to metadata.json
        manager.set_session_config_option(&session.id, "theme", "dark").await.unwrap();

        // Verify on disk
        let metadata_path = dir
            .path()
            .join("sessions")
            .join("test-project")
            .join(&session.id.0)
            .join("metadata.json");
        let content = std::fs::read_to_string(&metadata_path).unwrap();
        assert!(content.contains("\"theme\""));
        assert!(content.contains("\"dark\""));
        let restored =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());
        restored.restore_session(&session.id).await.unwrap();
        assert_eq!(
            restored.session_config_option(&session.id, "theme").await.as_deref(),
            Some("dark")
        );
    }

    #[tokio::test]
    async fn test_create_session_with_workflow_persistence() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "test-project".to_string());

        let yaml = r#"
name: persistent_loop
description: test
globals:
  max_tool_iterations: 3
steps:
  - id: init
    type: initialize
    config:
      goal: "test"
    transitions:
      - condition: on_complete
        next: end
"#;
        let workflow = WorkflowDefinition::from_yaml(yaml).unwrap();

        let session =
            manager.create_session_with_workflow("Persistent Loop".to_string(), workflow).await;

        let session_dir = dir.path().join("sessions").join("test-project").join(&session.id.0);
        assert!(session_dir.exists());
        assert!(session.workflow.is_some());
    }

    // ========================================================================
    // create_session_for_cwd tests (ACP session/new storage-path fix)
    // ========================================================================

    /// The actual bug this fixes: a `drift acp` process launched (or
    /// `--cwd`'d) from `a/` -- so this manager's own `project_name` encodes
    /// `a/` -- asked via ACP `session/new` to create a session for `a/b/`,
    /// must store that session under `a/b/`'s own project folder, not
    /// `a/`'s. Before `create_session_for_cwd` existed, every session was
    /// forced under the SERVING PROCESS's own project regardless of the
    /// cwd the client actually requested.
    #[tokio::test]
    async fn create_session_for_cwd_stores_under_the_requested_cwd_not_the_managers_own_project() {
        let dir = tempfile::tempdir().unwrap();
        // This manager's own project is "a" -- as if `drift acp` had been
        // launched from (or `--cwd`'d to) `/a`.
        let manager = SessionManager::with_persistence(dir.path().to_path_buf(), "-a".to_string());

        let requested_cwd = std::path::PathBuf::from("/a/b");
        let session =
            manager.create_session_for_cwd("ACP Session".to_string(), requested_cwd.clone()).await;

        let expected_project = drift_core_project_name_for_cwd(&requested_cwd);
        assert_ne!(
            expected_project, "-a",
            "sanity check: the two projects must actually differ for this test to mean anything"
        );

        let correct_dir = dir.path().join("sessions").join(&expected_project).join(&session.id.0);
        let wrong_dir = dir.path().join("sessions").join("-a").join(&session.id.0);
        assert!(
            correct_dir.exists(),
            "session must be stored under its own cwd's project folder {expected_project:?}"
        );
        assert!(
            !wrong_dir.exists(),
            "session must NOT be stored under the serving process's own project folder"
        );
        assert_eq!(session.cwd, Some(requested_cwd));
    }

    /// [`create_session_for_cwd`]'s workflow-carrying counterpart must have
    /// the same storage-path behavior.
    #[tokio::test]
    async fn create_session_with_workflow_for_cwd_stores_under_the_requested_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let manager = SessionManager::with_persistence(dir.path().to_path_buf(), "-a".to_string());
        let yaml = r#"
name: cwd_loop
description: test
globals:
  max_tool_iterations: 3
steps:
  - id: init
    type: initialize
    config:
      goal: "test"
    transitions:
      - condition: on_complete
        next: end
"#;
        let workflow = WorkflowDefinition::from_yaml(yaml).unwrap();
        let requested_cwd = std::path::PathBuf::from("/a/b");

        let session = manager
            .create_session_with_workflow_for_cwd(
                "Loop".to_string(),
                workflow,
                requested_cwd.clone(),
            )
            .await;

        let expected_project = drift_core_project_name_for_cwd(&requested_cwd);
        let correct_dir = dir.path().join("sessions").join(&expected_project).join(&session.id.0);
        assert!(correct_dir.exists());
        assert!(session.workflow.is_some());
    }

    /// A session created for a different cwd than the resuming process's
    /// own project must still be resumable -- the cross-project fallback
    /// `restore_session` needs specifically because of
    /// `create_session_for_cwd`'s storage location.
    #[tokio::test]
    async fn restore_session_finds_a_session_created_under_a_different_cwds_project() {
        let dir = tempfile::tempdir().unwrap();
        let requested_cwd = std::path::PathBuf::from("/a/b");
        let session_id;
        {
            // The creating process's own project is "-a".
            let creator =
                SessionManager::with_persistence(dir.path().to_path_buf(), "-a".to_string());
            let session = creator
                .create_session_for_cwd("ACP Session".to_string(), requested_cwd.clone())
                .await;
            session_id = session.id.clone();
        }

        // A resuming process whose own project also happens to be "-a"
        // (e.g. `--session <id>` invoked from the same shell) must still
        // find the session, even though it actually lives under `/a/b`'s
        // project folder, not `-a`'s.
        let resumer = SessionManager::with_persistence(dir.path().to_path_buf(), "-a".to_string());
        let restored = resumer.restore_session(&session_id).await;
        assert!(restored.is_some(), "cross-project fallback must locate the session");
        assert_eq!(restored.unwrap().cwd, Some(requested_cwd));
    }

    /// Local re-derivation of `project_name_for_cwd`'s encoding, so this
    /// test module doesn't have to depend on the exact crate-path spelling
    /// of the persistence-module function while still asserting the same
    /// scheme.
    fn drift_core_project_name_for_cwd(cwd: &std::path::Path) -> String {
        crate::persistence::project_name_for_cwd(cwd)
    }

    // ========================================================================
    // Session restore tests
    // ========================================================================

    #[tokio::test]
    async fn test_restore_session_loads_messages() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = SessionId("restore-test-1".to_string());

        // Simulate a session that was persisted previously
        {
            let store = SessionStore::new(dir.path(), "restore-project", &session_id.0).unwrap();
            store
                .init_metadata(&SessionMetadata {
                    id: session_id.0.clone(),
                    name: "Restore Session".to_string(),
                    created_at: chrono::Utc::now().to_rfc3339(),
                    model: None,
                    status: SessionStatus::Active,
                    project_name: "restore-project".to_string(),
                    mode: None,
                    config: HashMap::new(),
                    cwd: None,
                    project_id: None,
                    owner: None,
                })
                .unwrap();
            store
                .save_messages(
                    &[
                        Message::System(SystemMessage::new("system")),
                        Message::User(UserMessage::new("hello")),
                    ],
                    &[],
                    &[],
                )
                .unwrap();
        }

        // Now restore in a new SessionManager
        let manager = SessionManager::with_persistence(
            dir.path().to_path_buf(),
            "restore-project".to_string(),
        );

        let restored = manager.restore_session(&session_id).await;
        assert!(restored.is_some());
        let session = restored.unwrap();
        assert_eq!(session.name, "Restore Session");

        let messages = manager.get_messages(&session_id).await.unwrap();
        assert_eq!(messages.len(), 2);

        // Verify session_exists now returns true
        assert!(manager.session_exists(&session_id).await);
    }

    #[tokio::test]
    async fn test_restore_session_parses_created_at_from_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let session_id = SessionId("ts-test-session".to_string());

        // Write metadata with a known RFC 3339 timestamp
        {
            let store = SessionStore::new(dir.path(), "ts-project", &session_id.0).unwrap();
            store
                .init_metadata(&SessionMetadata {
                    id: session_id.0.clone(),
                    name: "TS Test".to_string(),
                    created_at: "2025-06-15T12:00:00Z".to_string(),
                    model: None,
                    status: SessionStatus::Active,
                    project_name: "ts-project".to_string(),
                    mode: None,
                    config: HashMap::new(),
                    cwd: None,
                    project_id: None,
                    owner: None,
                })
                .unwrap();
            store.save_messages(&[], &[], &[]).unwrap();
        }

        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "ts-project".to_string());
        let restored = manager.restore_session(&session_id).await;
        assert!(restored.is_some());
        let session = restored.unwrap();
        // "2025-06-15T12:00:00Z" = Unix timestamp 1749988800
        assert_eq!(session.created_at, 1749988800);
    }

    #[tokio::test]
    async fn test_restore_session_no_disk_returns_none() {
        let manager = SessionManager::with_persistence(
            tempfile::tempdir().unwrap().path().to_path_buf(),
            "empty-project".to_string(),
        );
        let fake_id = SessionId("nonexistent-session".to_string());
        let restored = manager.restore_session(&fake_id).await;
        assert!(restored.is_none());
    }

    /// A failed `restore_session` lookup (session id not found under this
    /// project) must not leave a stray empty directory behind on disk --
    /// this was a real bug: `SessionStore::new`'s `create_dir_all` ran even
    /// on a pure lookup that was about to fail, so probing a session id
    /// under the wrong project (e.g. resuming `--session <id>` from a
    /// different directory than the one it was created under) silently
    /// fabricated a permanent empty `<project>/<id>/` directory as a side
    /// effect of a failed lookup, instead of just reporting "not found".
    #[tokio::test]
    async fn test_restore_session_no_disk_does_not_create_a_stray_directory() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "wrong-project".to_string());
        let fake_id = SessionId("session-that-lives-elsewhere".to_string());

        let restored = manager.restore_session(&fake_id).await;
        assert!(restored.is_none());

        let phantom_dir = dir.path().join("sessions").join("wrong-project").join(&fake_id.0);
        assert!(
            !phantom_dir.exists(),
            "a failed restore must not create {phantom_dir:?} as a side effect"
        );
    }

    #[tokio::test]
    async fn test_restore_session_skips_when_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "mem-project".to_string());

        let session = manager.create_session("In Memory".to_string()).await;
        // Add a message so we can verify restore doesn't overwrite
        manager
            .add_message(&session.id, Message::User(UserMessage::new("original")))
            .await
            .unwrap();

        // restore_session should return None since session is already in memory
        let restored = manager.restore_session(&session.id).await;
        assert!(restored.is_none());

        // Messages should NOT be overwritten
        let messages = manager.get_messages(&session.id).await.unwrap();
        assert_eq!(messages.len(), 1);
    }

    #[tokio::test]
    async fn test_restore_session_without_persistence_returns_none() {
        let manager = SessionManager::new();
        let fake_id = SessionId("no-persist".to_string());
        let restored = manager.restore_session(&fake_id).await;
        assert!(restored.is_none());
    }

    #[tokio::test]
    async fn session_manager_accumulates_token_usage() {
        let mgr = SessionManager::new();
        mgr.create_session_with_id("s1", "test".to_string()).await;
        let id = SessionId("s1".to_string());

        // turn 1
        mgr.add_token_usage(&id, 100, 20, 5, 3).await;
        // turn 2
        mgr.add_token_usage(&id, 50, 10, 2, 0).await;

        let s = mgr.get_session(&id).await.expect("session");
        let u = s.token_usage;
        assert_eq!(u.input_tokens, 150);
        assert_eq!(u.output_tokens, 30);
        assert_eq!(u.cache_read_tokens, 7);
        assert_eq!(u.cache_creation_tokens, 3);
        // cache_hit == cache_read
        assert_eq!(u.cache_hit_tokens, 7);
        // total = sum of per-turn (cache_read + cache_creation + output)
        // turn1: 5+3+20=28; turn2: 2+0+10=12; sum=40
        assert_eq!(u.total_tokens, 40);
        // last_context_tokens is overwritten (not accumulated) each turn:
        // turn2 = input(50) + cache_read(2) + cache_creation(0) + output(10)
        assert_eq!(s.last_context_tokens, 62);
    }

    // ========================================================================
    // Plan tests
    // ========================================================================

    #[tokio::test]
    async fn plan_ops_round_trip_in_memory() {
        let mgr = SessionManager::new();
        let id = mgr.create_session("t".to_string()).await.id;

        let result = mgr
            .apply_plan_op(
                &id,
                crate::plan::PlanOp::Add { content: "step one".into(), order: None },
            )
            .await
            .unwrap();
        let added = match result {
            crate::plan::PlanOpResult::Item(item) => item,
            crate::plan::PlanOpResult::List(_) => panic!("Add must return a single Item"),
        };
        assert_eq!(added.content, "step one");
        assert!(mgr.has_open_plan_items(&id).await);

        mgr.apply_plan_op(&id, crate::plan::PlanOp::Close { id: 1 }).await.unwrap();
        assert!(!mgr.has_open_plan_items(&id).await);

        let snapshot = mgr.get_plan(&id).await.unwrap();
        assert_eq!(snapshot[0].status, crate::plan::PlanItemStatus::Closed);

        mgr.clear_plan(&id).await.unwrap();
        assert!(mgr.get_plan(&id).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn plan_op_unknown_id_maps_to_plan_error() {
        let mgr = SessionManager::new();
        let id = mgr.create_session("t".to_string()).await.id;
        let err = mgr.apply_plan_op(&id, crate::plan::PlanOp::Close { id: 99 }).await.unwrap_err();
        assert!(matches!(err, CoreError::PlanError(_)));
    }

    #[tokio::test]
    async fn test_save_messages_persists_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let manager =
            SessionManager::with_persistence(dir.path().to_path_buf(), "save-project".to_string());

        let session = manager.create_session_with_id("save-test-1", "Save Test".to_string()).await;

        manager.add_message(&session.id, Message::User(UserMessage::new("msg1"))).await.unwrap();
        manager
            .add_message(
                &session.id,
                Message::Assistant(AssistantMessage::new(
                    LanguageModelResponseContentType::Text("reply".to_string()),
                    None,
                )),
            )
            .await
            .unwrap();

        manager.save_messages(&session.id).await.unwrap();

        // Verify file was written
        let msg_path = dir
            .path()
            .join("sessions")
            .join("save-project")
            .join("save-test-1")
            .join("messages.json");
        assert!(msg_path.exists());

        let content = std::fs::read_to_string(&msg_path).unwrap();
        assert!(content.contains("msg1"));
        assert!(content.contains("reply"));
    }

    /// Regression test for a real ACP-mode responsiveness bug: while a turn
    /// is actively persisting messages (`add_messages`, on the hot path of
    /// every tool-call round/assistant response), a slash command's own read
    /// of the same manager's session state (`get_messages`, `get_session`,
    /// `/recent`'s `recent_previews`, ...) used to have to wait for that
    /// disk write's `sessions.write()` critical section -- which used to
    /// include the actual blocking `fsync` -- to release. This held up a
    /// slash command's reply for as long as the write's own disk I/O took,
    /// even though the two have nothing to do with each other.
    ///
    /// Simulated here by holding this session's own `persist_guard` (as
    /// `add_messages` does for the duration of its disk write) and proving a
    /// concurrent read of `self.sessions` still resolves immediately rather
    /// than waiting on it.
    #[tokio::test]
    async fn a_read_of_session_state_is_not_blocked_by_an_in_flight_persist_guard() {
        let mgr = SessionManager::new();
        let session = mgr.create_session("t".to_string()).await;
        mgr.add_message(&session.id, Message::User(UserMessage::new("hi"))).await.unwrap();

        let persist_guard = mgr.persist_guard(&session.id).await;
        let _held = persist_guard.lock().await;

        // If get_messages incorrectly needed the persist guard (the bug this
        // guards against), this would hang until `_held` is dropped -- the
        // timeout turns that hang into a clear test failure instead of the
        // whole suite stalling.
        let read = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            mgr.get_messages(&session.id),
        )
        .await;
        assert!(
            read.is_ok(),
            "reading session state must not block on another session write's persist_guard"
        );
        assert_eq!(read.unwrap().unwrap().len(), 1);
    }

    // ========================================================================
    // Background task tests
    // ========================================================================

    #[tokio::test]
    async fn cancelling_all_of_a_sessions_tasks_stops_the_running_ones_and_keeps_finished_ones() {
        let mgr = SessionManager::new();
        let a = mgr.create_session("a".to_string()).await;
        let b = mgr.create_session("b".to_string()).await;
        let (_, t1, _) = mgr.register_background_task(&a.id, "shell_exec", "one".into()).await;
        let (_, t2, _) = mgr.register_background_task(&a.id, "shell_exec", "two".into()).await;
        let (done, t3, _) = mgr.register_background_task(&a.id, "shell_exec", "three".into()).await;
        mgr.complete_background_task(
            &a.id,
            &done,
            BackgroundTaskStatus::Completed,
            Some("ok".into()),
        )
        .await;
        let (_, other, _) = mgr.register_background_task(&b.id, "shell_exec", "other".into()).await;

        assert_eq!(mgr.cancel_all_background_tasks(&a.id).await, 2, "two were running");
        assert!(t1.is_cancelled() && t2.is_cancelled());
        assert!(!t3.is_cancelled(), "a finished task has nothing to stop");
        assert!(!other.is_cancelled(), "another session's task is not touched");
        let left = mgr.list_background_tasks(&a.id).await;
        assert_eq!(left.len(), 1, "only the finished one stays listed");
        assert_eq!(left[0].status, BackgroundTaskStatus::Completed);
        assert_eq!(mgr.cancel_all_background_tasks(&a.id).await, 0, "nothing left to cancel");
    }

    #[tokio::test]
    async fn cancelling_every_task_reaches_every_session() {
        let mgr = SessionManager::new();
        let a = mgr.create_session("a".to_string()).await;
        let b = mgr.create_session("b".to_string()).await;
        let (_, ta, _) = mgr.register_background_task(&a.id, "shell_exec", "a".into()).await;
        let (_, tb, _) = mgr.register_background_task(&b.id, "script_exec", "b".into()).await;
        assert_eq!(mgr.cancel_every_background_task().await, 2);
        assert!(ta.is_cancelled() && tb.is_cancelled());
        assert_eq!(mgr.cancel_every_background_task().await, 0);
    }

    #[tokio::test]
    async fn cancelling_the_tasks_of_a_session_with_none_is_not_an_error() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("s".to_string()).await;
        assert_eq!(mgr.cancel_all_background_tasks(&s.id).await, 0);
        assert_eq!(mgr.cancel_all_background_tasks(&SessionId("unknown".into())).await, 0);
    }

    #[tokio::test]
    async fn register_background_task_returns_monotonic_ids_per_session() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let (id1, _token1, _progress1) =
            mgr.register_background_task(&s.id, "web_crawl", "crawling a".to_string()).await;
        let (id2, _token2, _progress2) =
            mgr.register_background_task(&s.id, "web_crawl", "crawling b".to_string()).await;
        assert_eq!(id1, "task-1");
        assert_eq!(id2, "task-2");
    }

    #[tokio::test]
    async fn list_background_tasks_reflects_registration_and_completion() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let (task_id, _token, _progress) =
            mgr.register_background_task(&s.id, "web_crawl", "crawling x".to_string()).await;

        let tasks = mgr.list_background_tasks(&s.id).await;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].id, task_id);
        assert_eq!(tasks[0].status, BackgroundTaskStatus::Running);
        assert!(tasks[0].finished_at.is_none());

        mgr.complete_background_task(
            &s.id,
            &task_id,
            BackgroundTaskStatus::Completed,
            Some("done".to_string()),
        )
        .await;

        let tasks = mgr.list_background_tasks(&s.id).await;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].status, BackgroundTaskStatus::Completed);
        assert!(tasks[0].finished_at.is_some());
        assert_eq!(tasks[0].result_summary.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn background_task_progress_handle_is_shared_and_last_value_wins() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let (task_id, _token, progress) =
            mgr.register_background_task(&s.id, "web_crawl", "crawling x".to_string()).await;

        // Fresh task: no progress reported yet.
        let tasks = mgr.list_background_tasks(&s.id).await;
        assert_eq!(tasks[0].id, task_id);
        assert!(tasks[0].progress.read().unwrap().is_none());

        // The "task" side writes through the handle it was given...
        *progress.write().unwrap() = Some(serde_json::json!({ "fetched": 1, "pending": 9 }));

        // ...and the registry's own copy (as returned by list_background_tasks)
        // observes the same value, since both alias the same RwLock cell.
        let tasks = mgr.list_background_tasks(&s.id).await;
        assert_eq!(
            *tasks[0].progress.read().unwrap(),
            Some(serde_json::json!({ "fetched": 1, "pending": 9 }))
        );

        // Last value wins: a second write overwrites, it doesn't accumulate.
        *progress.write().unwrap() = Some(serde_json::json!({ "fetched": 2, "pending": 8 }));
        let tasks = mgr.list_background_tasks(&s.id).await;
        assert_eq!(
            *tasks[0].progress.read().unwrap(),
            Some(serde_json::json!({ "fetched": 2, "pending": 8 }))
        );
    }

    #[tokio::test]
    async fn complete_background_task_is_noop_for_unknown_id() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        // No task registered at all — should not panic.
        mgr.complete_background_task(&s.id, "task-999", BackgroundTaskStatus::Completed, None)
            .await;
        assert!(mgr.list_background_tasks(&s.id).await.is_empty());
    }

    #[tokio::test]
    async fn cancel_background_task_fires_token_and_removes_it_from_the_list() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let (task_id, token, _progress) =
            mgr.register_background_task(&s.id, "web_crawl", "crawling x".to_string()).await;

        assert!(!token.is_cancelled());
        mgr.cancel_background_task(&s.id, &task_id).await.unwrap();
        assert!(token.is_cancelled());

        // A cancelled task has no result worth keeping around -- unlike
        // Completed/Failed, it should simply disappear from the listing.
        assert!(mgr.list_background_tasks(&s.id).await.is_empty());
    }

    #[tokio::test]
    async fn cancel_background_task_errors_for_unknown_id() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let result = mgr.cancel_background_task(&s.id, "task-does-not-exist").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn cancel_background_task_errors_for_already_finished_task() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let (task_id, _token, _progress) =
            mgr.register_background_task(&s.id, "web_crawl", "crawling x".to_string()).await;
        mgr.complete_background_task(&s.id, &task_id, BackgroundTaskStatus::Completed, None).await;

        let result = mgr.cancel_background_task(&s.id, &task_id).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn background_tasks_are_scoped_per_session() {
        let mgr = SessionManager::new();
        let s1 = mgr.create_session("a".to_string()).await;
        let s2 = mgr.create_session("b".to_string()).await;
        mgr.register_background_task(&s1.id, "web_crawl", "crawling a".to_string()).await;

        assert_eq!(mgr.list_background_tasks(&s1.id).await.len(), 1);
        assert!(mgr.list_background_tasks(&s2.id).await.is_empty());
    }

    // ========================================================================
    // Delegation session (nested persistence) tests
    // ========================================================================

    #[tokio::test]
    async fn create_delegation_session_persists_nested_under_its_parent_sessions_own_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let mgr =
            SessionManager::with_persistence(tmp.path().to_path_buf(), "myproject".to_string());
        let parent = mgr.create_session_with_id("parent-1", "Parent".to_string()).await;
        mgr.create_delegation_session(&parent.id, "sub-1", "Delegation".to_string()).await;

        let expected = tmp
            .path()
            .join("sessions")
            .join("myproject")
            .join("parent-1")
            .join("delegations")
            .join("sub-1");
        assert!(
            expected.join("metadata.json").exists(),
            "delegation must be nested under its own parent session's directory, not the \
             project's top level: {expected:?}"
        );
    }

    #[tokio::test]
    async fn create_delegation_session_without_persistence_is_in_memory_only() {
        let mgr = SessionManager::new();
        let parent = mgr.create_session_with_id("parent-1", "Parent".to_string()).await;
        let session =
            mgr.create_delegation_session(&parent.id, "sub-1", "Delegation".to_string()).await;
        assert!(session.store.is_none());
        // Still tracked in memory even without persistence.
        assert!(mgr.session_exists(&session.id).await);
    }

    #[tokio::test]
    async fn only_delegation_sessions_are_reported_as_delegations() {
        let mgr = SessionManager::new();
        let parent = mgr.create_session("parent".to_string()).await;
        let sub =
            mgr.create_delegation_session(&parent.id, "sub-1", "Delegation".to_string()).await;

        let ids = mgr.delegation_session_ids().await;

        assert!(ids.contains(&sub.id));
        assert!(!ids.contains(&parent.id));
    }

    #[tokio::test]
    async fn create_delegation_session_is_retrievable_by_id() {
        let mgr = SessionManager::new();
        let parent = mgr.create_session_with_id("parent-1", "Parent".to_string()).await;
        mgr.create_delegation_session(&parent.id, "sub-1", "Delegation".to_string()).await;
        let fetched = mgr.get_session(&SessionId("sub-1".to_string())).await;
        assert!(fetched.is_ok());
        assert_eq!(fetched.unwrap().name, "Delegation");
    }

    #[tokio::test]
    async fn create_delegation_session_falls_back_to_in_memory_when_the_parent_has_no_store() {
        // Persistence is configured for the manager, but the parent session
        // itself was created with no persisted store of its own (e.g.
        // created via `create_session_with_id` under a
        // `--no-session-persistence` process, or simply an unknown/bogus
        // parent id) -- a delegation cannot gain persistence its own
        // parent doesn't have.
        let tmp = tempfile::tempdir().unwrap();
        let mgr =
            SessionManager::with_persistence(tmp.path().to_path_buf(), "myproject".to_string());
        let unknown_parent = SessionId("does-not-exist".to_string());
        let session =
            mgr.create_delegation_session(&unknown_parent, "sub-1", "Delegation".to_string()).await;
        assert!(session.store.is_none());
    }

    // ========================================================================
    // Delegation tests
    // ========================================================================

    #[tokio::test]
    async fn allocate_delegation_id_returns_monotonic_ids_per_parent_session() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        assert_eq!(mgr.allocate_delegation_id(&s.id).await, "1");
        assert_eq!(mgr.allocate_delegation_id(&s.id).await, "2");
    }

    #[tokio::test]
    async fn list_delegations_reflects_registration_and_completion() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let deleg_id = mgr.allocate_delegation_id(&s.id).await;
        let (deleg_id, ..) = mgr
            .register_delegation(
                &s.id,
                deleg_id,
                SessionId("sub-1".to_string()),
                "do the thing".to_string(),
                Some("openai".to_string()),
            )
            .await;

        let delegations = mgr.list_delegations(&s.id).await;
        assert_eq!(delegations.len(), 1);
        assert_eq!(delegations[0].id, deleg_id);
        assert_eq!(delegations[0].sub_session_id, SessionId("sub-1".to_string()));
        assert_eq!(delegations[0].prompt, "do the thing");
        assert_eq!(delegations[0].provider_name.as_deref(), Some("openai"));
        assert_eq!(delegations[0].status, BackgroundTaskStatus::Running);
        assert!(delegations[0].finished_at.is_none());

        mgr.complete_delegation(
            &s.id,
            &deleg_id,
            BackgroundTaskStatus::Completed,
            Some("done".to_string()),
        )
        .await;

        let delegations = mgr.list_delegations(&s.id).await;
        assert_eq!(delegations[0].status, BackgroundTaskStatus::Completed);
        assert!(delegations[0].finished_at.is_some());
        assert_eq!(delegations[0].result_summary.as_deref(), Some("done"));
    }

    #[tokio::test]
    async fn get_delegation_finds_by_id_and_is_none_for_unknown() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let deleg_id = mgr.allocate_delegation_id(&s.id).await;
        let (deleg_id, ..) = mgr
            .register_delegation(
                &s.id,
                deleg_id,
                SessionId("sub-1".to_string()),
                "task".to_string(),
                None,
            )
            .await;

        assert!(mgr.get_delegation(&s.id, &deleg_id).await.is_some());
        assert!(mgr.get_delegation(&s.id, "deleg-does-not-exist").await.is_none());
    }

    #[tokio::test]
    async fn complete_delegation_is_noop_for_unknown_id() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        mgr.complete_delegation(&s.id, "deleg-999", BackgroundTaskStatus::Completed, None).await;
        assert!(mgr.list_delegations(&s.id).await.is_empty());
    }

    #[tokio::test]
    async fn cancel_delegation_fires_token_and_marks_cancelled_but_keeps_the_entry() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let deleg_id = mgr.allocate_delegation_id(&s.id).await;
        let (deleg_id, token, ..) = mgr
            .register_delegation(
                &s.id,
                deleg_id,
                SessionId("sub-1".to_string()),
                "task".to_string(),
                None,
            )
            .await;

        assert!(!token.is_cancelled());
        mgr.cancel_delegation(&s.id, &deleg_id).await.unwrap();
        assert!(token.is_cancelled());

        // Unlike background tasks, a cancelled delegation's persisted
        // sub-session is still worth pointing to afterward -- so the entry
        // stays listed, now as Cancelled, rather than disappearing.
        let delegations = mgr.list_delegations(&s.id).await;
        assert_eq!(delegations.len(), 1);
        assert_eq!(delegations[0].status, BackgroundTaskStatus::Cancelled);
        assert!(delegations[0].finished_at.is_some());
    }

    #[tokio::test]
    async fn cancel_delegation_errors_for_unknown_id() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let result = mgr.cancel_delegation(&s.id, "deleg-does-not-exist").await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn cancel_delegation_errors_for_already_finished_delegation() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let deleg_id = mgr.allocate_delegation_id(&s.id).await;
        let (deleg_id, ..) = mgr
            .register_delegation(
                &s.id,
                deleg_id,
                SessionId("sub-1".to_string()),
                "task".to_string(),
                None,
            )
            .await;
        mgr.complete_delegation(&s.id, &deleg_id, BackgroundTaskStatus::Completed, None).await;

        let result = mgr.cancel_delegation(&s.id, &deleg_id).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn delegations_are_scoped_per_parent_session() {
        let mgr = SessionManager::new();
        let s1 = mgr.create_session("a".to_string()).await;
        let s2 = mgr.create_session("b".to_string()).await;
        let deleg_id = mgr.allocate_delegation_id(&s1.id).await;
        mgr.register_delegation(
            &s1.id,
            deleg_id,
            SessionId("sub-1".to_string()),
            "task".to_string(),
            None,
        )
        .await;

        assert_eq!(mgr.list_delegations(&s1.id).await.len(), 1);
        assert!(mgr.list_delegations(&s2.id).await.is_empty());
    }

    #[tokio::test]
    async fn delegation_mailbox_forwards_messages_to_the_registered_receiver() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let deleg_id = mgr.allocate_delegation_id(&s.id).await;
        let (deleg_id, _token, mut mailbox_rx, _queue) = mgr
            .register_delegation(
                &s.id,
                deleg_id,
                SessionId("sub-1".to_string()),
                "task".to_string(),
                None,
            )
            .await;
        let delegations = mgr.list_delegations(&s.id).await;
        let deleg = delegations.iter().find(|d| d.id == deleg_id).unwrap();

        deleg.mailbox_tx.send(aisdk::core::messages::Message::User("follow-up".into())).unwrap();
        let received = mailbox_rx.recv().await.unwrap();
        match received {
            aisdk::core::messages::Message::User(u) => assert_eq!(u.content, "follow-up"),
            other => panic!("expected a User message, got {other:?}"),
        }
    }

    // ---- running_work: what a worker reports as "busy" -------------------------------------

    #[tokio::test]
    async fn running_work_is_empty_for_a_fresh_manager() {
        assert_eq!(SessionManager::new().running_work().await, RunningWork::default());
    }

    #[tokio::test]
    async fn running_work_separates_wakeups_from_other_background_tasks() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        mgr.register_background_task(&s.id, "web_crawl", "a".into()).await;
        mgr.register_background_task(&s.id, "web_crawl", "b".into()).await;
        mgr.register_background_task(&s.id, SCHEDULE_WAKEUP_KIND, "w".into()).await;
        assert_eq!(
            mgr.running_work().await,
            RunningWork { background_tasks: 2, pending_wakeups: 1 }
        );
    }

    #[tokio::test]
    async fn running_work_counts_across_sessions_and_stops_counting_what_finished() {
        let mgr = SessionManager::new();
        let (a, b) =
            (mgr.create_session("a".to_string()).await, mgr.create_session("b".to_string()).await);
        let (ta, _, _) = mgr.register_background_task(&a.id, "web_crawl", "x".into()).await;
        let (wb, _, _) =
            mgr.register_background_task(&b.id, SCHEDULE_WAKEUP_KIND, "w".into()).await;
        assert_eq!(
            mgr.running_work().await,
            RunningWork { background_tasks: 1, pending_wakeups: 1 }
        );

        mgr.complete_background_task(&a.id, &ta, BackgroundTaskStatus::Completed, None).await;
        assert_eq!(
            mgr.running_work().await,
            RunningWork { background_tasks: 0, pending_wakeups: 1 }
        );
        mgr.complete_background_task(&b.id, &wb, BackgroundTaskStatus::Completed, None).await;
        assert_eq!(mgr.running_work().await, RunningWork::default());
    }

    #[tokio::test]
    async fn a_failed_or_cancelled_task_is_not_running() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let (failed, _, _) = mgr.register_background_task(&s.id, "web_crawl", "x".into()).await;
        let (wake, _, _) =
            mgr.register_background_task(&s.id, SCHEDULE_WAKEUP_KIND, "w".into()).await;
        mgr.complete_background_task(&s.id, &failed, BackgroundTaskStatus::Failed, None).await;
        mgr.cancel_background_task(&s.id, &wake).await.unwrap();
        assert_eq!(mgr.running_work().await, RunningWork::default());
    }

    #[tokio::test]
    async fn a_running_delegation_counts_as_a_background_task_until_it_completes() {
        let mgr = SessionManager::new();
        let s = mgr.create_session("t".to_string()).await;
        let sub = mgr.create_delegation_session(&s.id, "sub-1", "d".into()).await;
        mgr.register_delegation(&s.id, "1".into(), sub.id.clone(), "p".into(), None).await;
        assert_eq!(
            mgr.running_work().await,
            RunningWork { background_tasks: 1, pending_wakeups: 0 }
        );
        mgr.complete_delegation(&s.id, "1", BackgroundTaskStatus::Completed, None).await;
        assert_eq!(mgr.running_work().await, RunningWork::default());
    }
}
