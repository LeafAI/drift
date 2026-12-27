//! ACP Server - Agent Client Protocol Server Implementation
//!
//! Implements the ACP server wiring layer for the Drift AI agent framework,
//! handling stdio transport, prompt requests, and MCP tool registration.

use crate::acp_permission::PermissionRuntime;
use crate::config::CompactionConfig;
use crate::session_lanes::{LIST_LANE, NEW_SESSION_LANE, OTHER_LANE, SessionLanes};
use agent_client_protocol::schema::v1::{
    AgentCapabilities, AuthenticateRequest, AuthenticateResponse, AvailableCommandsUpdate,
    ClientCapabilities, CloseSessionRequest, CloseSessionResponse, ContentBlock, ContentChunk,
    DeleteSessionRequest, DeleteSessionResponse, InitializeRequest, InitializeResponse,
    ListSessionsRequest, ListSessionsResponse, LoadSessionRequest, LoadSessionResponse, McpServer,
    NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse, ResumeSessionRequest,
    ResumeSessionResponse, SessionCapabilities, SessionCloseCapabilities,
    SessionDeleteCapabilities, SessionId, SessionInfo, SessionInfoUpdate, SessionListCapabilities,
    SessionMode, SessionModeState, SessionNotification, SessionResumeCapabilities, SessionUpdate,
    SetSessionConfigOptionRequest, SetSessionConfigOptionResponse, SetSessionModeRequest,
    SetSessionModeResponse, StopReason, TextContent, UsageUpdate,
};
use agent_client_protocol::schema::v1::{
    CancelNotification, Content as AcpContent, ToolCall as AcpToolCall, ToolCallContent,
    ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind as AcpToolKind,
};
use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo, ConnectionTo, Dispatch, Error as AcpError,
    on_receive_notification, on_receive_request,
};
use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::messages::Message;
use aisdk::core::tools::{ToolCallInfo, ToolResultInfo as AisdkToolResultInfo};
use drift_core::permissions::{Decision, PermissionSet};
use drift_core::{
    ProviderIoEvent, SessionContext, SessionId as DriftSessionId, SessionManager, StepContext,
    StoredMessage, TrajectoryEvent,
    workflow::{StepOutput, StepType, WorkflowDefinition, WorkflowEngine, WorkflowGlobals},
};
use drift_provider::{
    DriftProvider, DriftProviderConfig, TextGenerator, ToolCall, ToolResult,
    create_cancellable_tool_list_from_registry,
};
use drift_script::{BindingProvider, Environment, Interpreter, ScriptParser};
use drift_script_ai::{AcpBinding, DriftScriptAi, MemoryBinding};
use drift_tools::hooks_config::HookEvent;
use drift_tools::hooks_engine::{HookDecision, run_hooks};
use drift_tools::{
    McpClientManager, McpClientProvider, McpServerConfig, McpServersConfig, McpTransport,
    PromptedCall, ResolvedPermission, ToolRegistry,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};
use thiserror::Error;
use tokio::sync::{Mutex, Notify};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::{debug, error, info, warn};

/// A lightweight, clonable cancellation signal for an in-flight prompt turn.
///
/// `cancel()` is called from the `session/cancel` notification handler (which
/// runs on the dispatch loop and must not block), while the prompt task awaits
/// [`cancelled`](CancelToken::cancelled) inside a `tokio::select!`.
#[derive(Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl CancelToken {
    /// Signals cancellation and wakes any task awaiting [`cancelled`].
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    /// Returns true once [`cancel`](CancelToken::cancel) has been called.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Resolves as soon as cancellation has been (or is) signalled.
    ///
    /// Registers the wakeup future before re-checking the flag so a `cancel()`
    /// racing with this call cannot be missed.
    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }

    /// True when `other` is the same underlying token (same `Arc` cells),
    /// not merely an equal-state clone.
    fn same_token(&self, other: &CancelToken) -> bool {
        Arc::ptr_eq(&self.flag, &other.flag)
    }
}

/// Removes `session_id`'s registry entry only if it still holds `token`.
/// A preempting turn inserts *its* token before the preempted turn unwinds;
/// an unconditional `remove` in the preempted turn's cleanup would delete
/// the preemptor's token, leaving the new turn un-preemptible (a later
/// `session/cancel` or preempting prompt would find nothing to cancel).
async fn remove_cancel_token_if_same(
    registry: &CancelRegistry,
    session_id: &str,
    token: &CancelToken,
) {
    let mut map = registry.lock().await;
    if map.get(session_id).is_some_and(|t| t.same_token(token)) {
        map.remove(session_id);
    }
}

pub(crate) const SESSION_ATTACH_METHOD: &str = "_cc.leafai/session/attach";
pub(crate) const SESSION_DETACH_METHOD: &str = "_cc.leafai/session/detach";
pub(crate) const SESSION_REVOKED_METHOD: &str = "_cc.leafai/session/revoked";
pub(crate) const SESSION_ATTACH_CAPABILITY: &str = "cc.leafai/sessionAttachment";
pub(crate) const SESSION_ENQUEUE_METHOD: &str = "_cc.leafai/session/enqueue";
pub(crate) const SESSION_PROMOTE_METHOD: &str = "_cc.leafai/session/promote";
pub(crate) const SESSION_DEQUEUE_METHOD: &str = "_cc.leafai/session/dequeue";
const SESSION_QUEUE_PROGRESS: &str = "_cc.leafai/session/queueProgress";
pub(crate) const SESSION_QUEUE_CAPABILITY: &str = "cc.leafai/sessionQueue";

/// Registry of cancellation tokens keyed by ACP session id.
type CancelRegistry = Arc<Mutex<HashMap<String, CancelToken>>>;

/// Identifies one physical ACP connection (one WebSocket socket, or the
/// single stdio connection for the process's lifetime), independent of the
/// `ConnectionTo<Client>` handle itself (which exposes no equality/identity
/// operation). Compared with [`Arc::ptr_eq`], mirroring
/// [`CancelToken::same_token`]'s pattern for the analogous "is this still
/// the same logical thing" check on [`CancelRegistry`].
///
/// Under the stdio transport there is exactly one connection for the whole
/// process, so its epoch is created once and never needs to be checked --
/// the process exits when it closes. Under the WebSocket transport
/// (`acp_ws`), a fresh epoch is created per accepted TCP connection so its
/// registry entries can be identified and removed when that connection
/// closes, without disturbing entries a newer connection may have since
/// inserted for the same session id (see [`AcpServer::remove_connections_for_epoch`]).
pub(crate) type ConnectionEpoch = Arc<ConnectionMeta>;

/// What is known about one connection beyond its identity as a registry key.
///
/// Carried inside the [`ConnectionEpoch`] so everything that already holds the
/// epoch can ask who the connection belongs to. `owner` is `None` for stdio
/// and for a WebSocket served without login; with login it is the
/// authenticated user whose session admitted the connection. Features that
/// must only ever act among one user's own connections (approval prompts, and
/// later per-user storage) key off this rather than re-deriving identity.
#[derive(Debug)]
pub(crate) struct ConnectionMeta {
    owner: Option<String>,
    peer: AtomicBool,
    /// The client asked to be told how much of a session it has been sent.
    checkpoints: AtomicBool,
    closed: AtomicBool,
    trusted_local: bool,
    /// Set only for transports that support session-owned turns.
    pub(crate) revoked: Option<drift_core::agent_link::AuthorizationExpiry>,
    /// This connection's identity to the approval broker. One per connection,
    /// however many sessions it attaches to.
    channel: drift_approval::ChannelId,
}

impl Default for ConnectionMeta {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ConnectionMeta {
    pub(crate) fn new(owner: Option<String>) -> Self {
        Self {
            owner,
            peer: AtomicBool::new(false),
            checkpoints: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            trusted_local: false,
            revoked: None,
            channel: drift_approval::ChannelId::fresh(),
        }
    }

    // Only the Zulip bridge mints a trusted-local connection.
    #[cfg(feature = "zulip")]
    pub(crate) fn new_trusted_local() -> Self {
        Self { trusted_local: true, ..Self::new(None) }
    }

    pub(crate) fn is_trusted_local(&self) -> bool {
        self.trusted_local
    }

    pub(crate) fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    fn mark_peer(&self) {
        self.peer.store(true, Ordering::SeqCst);
    }
    fn is_peer(&self) -> bool {
        self.peer.load(Ordering::SeqCst)
    }

    pub(crate) fn channel(&self) -> drift_approval::ChannelId {
        self.channel
    }
}

/// Registry of live ACP connections keyed by session id, so a background
/// task started from outside the request-handler scope (`schedule_wakeup`'s
/// deferred re-prompt, `web_crawl`/`delegate`'s background completion
/// notices) can still push session updates -- and, if the turn errors, an
/// error notification -- to every client currently attached to that session,
/// not just whichever one happened to prompt it most recently.
///
/// One session id can map to *more than one* connection: under the
/// WebSocket transport, several clients can independently attach to the
/// same session id -- by `session/prompt`ing it themselves, or by
/// `session/load`/`session/resume`ing it purely to observe another
/// connection's turns (there is no per-connection session affinity -- see
/// `ServerState`'s own doc) -- and all of them should receive a background
/// task's live notifications, not just the last one to prompt. All three
/// request handlers (`handle_prompt_request`, `handle_load_session`,
/// `handle_resume_session`) register their connection here for exactly
/// this reason: an attach-only client that never sends its own
/// `session/prompt` must still see another connection's live turns, not
/// just the one-time history replay `session/load` performs at attach time.
/// See [`ConnectionRegistry::fanout`] for the "send to everyone" access
/// pattern and [`ConnectionRegistry::pick_one`] for the "I need exactly one
/// connection to bind a request/response round-trip to" pattern (used by
/// the permission prompter and client-tool invoker, where "ask all clients"
/// has no sensible meaning for a single decision).
///
/// Each entry is paired with the [`ConnectionEpoch`] of the connection that
/// inserted it. Under stdio, entries are intentionally never removed: an ACP
/// session has no explicit "disconnected" signal short of the whole process
/// exiting, and a stale entry is harmless there — sending on a closed
/// connection is a no-op failure the wakeup task already treats as "give up
/// silently". Under WebSocket, where the process stays alive across many
/// connections, `acp_ws` removes a connection's entries via
/// [`AcpServer::remove_connections_for_epoch`] once that connection closes,
/// so a long-lived process doesn't accumulate one zombie `ConnectionTo`
/// handle per session ever prompted.
/// One session id's live connections: every `(epoch, connection)` pair
/// currently attached to it, oldest first.
struct ConnectionEntry {
    epoch: ConnectionEpoch,
    connection: ConnectionTo<Client>,
    // An attach-only observer receives notifications, never client tool calls.
    interactive: bool,
}
type ConnectionEntries = Vec<ConnectionEntry>;

#[derive(Clone, Default)]
pub struct ConnectionRegistry {
    inner: Arc<Mutex<HashMap<String, ConnectionEntries>>>,
    shared: Arc<std::sync::Mutex<HashMap<String, Option<String>>>>,
    pub(crate) prompts: crate::prompt_queue::PromptQueues,
    /// Who may answer an approval prompt for each session. Kept beside the
    /// connection list because both change at the same moments: a connection
    /// attaching to a session, and a connection closing.
    approvals: crate::acp_permission::ApprovalBrokerHandle,
}

impl ConnectionRegistry {
    /// Process-local, default-deny policy for peer connections.
    fn shared_with(&self, id: &str, epoch: &ConnectionEpoch) -> bool {
        self.shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .is_some_and(|owner| owner.as_deref() == epoch.owner())
    }

    pub(crate) fn permits(&self, id: &str, epoch: &ConnectionEpoch) -> bool {
        if epoch.is_trusted_local() {
            return true;
        }
        !self.known_foreign(id, epoch) && (!epoch.is_peer() || self.shared_with(id, epoch))
    }

    async fn enter_peer_mode(&self, epoch: &ConnectionEpoch) {
        let mut map = self.inner.lock().await;
        if epoch.is_peer() {
            return;
        }
        epoch.mark_peer();
        self.approvals.detach(epoch.channel());
        map.retain(|_, entries| {
            entries.retain(|entry| !Arc::ptr_eq(&entry.epoch, epoch));
            !entries.is_empty()
        });
    }

    pub(crate) async fn share_session(&self, id: &str, owner: Option<&str>, allow: bool) -> usize {
        let mut map = self.inner.lock().await;
        let mut shared = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        if allow {
            shared.insert(id.to_string(), owner.map(str::to_string));
            return 0;
        }
        shared.remove(id);
        let Some(entries) = map.get_mut(id) else { return 0 };
        let mut revoked = 0;
        entries.retain(|entry| {
            if entry.epoch.is_peer() {
                self.approvals.detach_session(id, entry.epoch.channel());
                if let Ok(notification) = agent_client_protocol::UntypedMessage::new(
                    SESSION_REVOKED_METHOD,
                    serde_json::json!({"sessionId":id}),
                ) {
                    let _ = entry.connection.send_notification(notification);
                }
                revoked += 1;
                false
            } else {
                true
            }
        });
        if entries.is_empty() {
            map.remove(id);
        }
        revoked
    }

    pub(crate) fn shared_sessions(&self, owner: Option<&str>) -> Vec<String> {
        let mut ids: Vec<_> = self
            .shared
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .filter(|(_, principal)| principal.as_deref() == owner)
            .map(|(id, _)| id.clone())
            .collect();
        ids.sort();
        ids
    }

    pub(crate) fn may_share(&self, id: &str, owner: Option<&str>) -> bool {
        match self.approvals.owner_of(id) {
            Some(principal) => principal.as_deref() == owner,
            None => owner.is_none(),
        }
    }

    /// Records `connection` as attached to `session_id`, tagged with
    /// `epoch`. Idempotent per `(session_id, epoch)` pair: re-inserting for
    /// a connection that's already recorded for this session (e.g. a
    /// second `session/prompt` over the same WebSocket connection) replaces
    /// its existing entry rather than accumulating a duplicate, since the
    /// `ConnectionTo` handle itself may differ in identity even though it's
    /// the same logical connection.
    pub(crate) async fn insert(
        &self,
        session_id: String,
        epoch: ConnectionEpoch,
        connection: ConnectionTo<Client>,
    ) -> bool {
        let mut map = self.inner.lock().await;
        if !self.permits(&session_id, &epoch) {
            return false;
        }
        // A queued request may outlive the sender. Never re-register a
        // connection whose transport has already been removed.
        if epoch.closed.load(Ordering::SeqCst) {
            return self.approvals.claim(&session_id, &epoch.owner().map(str::to_string));
        }
        if epoch.is_peer() {
            self.approvals.claim(&session_id, &epoch.owner().map(str::to_string));
        } else {
            self.approvals.attach(
                &session_id,
                epoch.channel(),
                epoch.owner().map(str::to_string),
                Arc::new(crate::acp_permission::AcpChannel::new(connection.clone())),
            );
        }
        let entries = map.entry(session_id).or_default();
        entries.retain(|entry| !Arc::ptr_eq(&entry.epoch, &epoch));
        let interactive = !epoch.is_peer();
        entries.push(ConnectionEntry { epoch, connection, interactive });
        true
    }

    /// Attach as a live observer, without claiming ownership or asking this
    /// client to answer already-pending approvals. An existing registration
    /// remains unchanged. Prompting later uses the regular insert path.
    pub(crate) async fn attach_observer(
        &self,
        session_id: &str,
        epoch: &ConnectionEpoch,
        connection: ConnectionTo<Client>,
    ) -> Option<usize> {
        let mut map = self.inner.lock().await;
        if !self.shared_with(session_id, epoch) || !self.can_observe(session_id, epoch) {
            return None;
        }
        let entries = map.entry(session_id.to_string()).or_default();
        if !entries.iter().any(|entry| Arc::ptr_eq(&entry.epoch, epoch)) {
            entries.push(ConnectionEntry { epoch: epoch.clone(), connection, interactive: false });
        }
        Some(entries.len())
    }

    pub(crate) async fn detach_session(
        &self,
        session_id: &str,
        epoch: &ConnectionEpoch,
    ) -> (bool, usize) {
        let mut map = self.inner.lock().await;
        self.approvals.detach_session(session_id, epoch.channel());
        let Some(entries) = map.get_mut(session_id) else { return (false, 0) };
        let before = entries.len();
        entries.retain(|entry| !Arc::ptr_eq(&entry.epoch, epoch));
        let count = entries.len();
        if count == 0 {
            map.remove(session_id);
        }
        (before != count, count)
    }

    pub(crate) async fn connection_count(&self, session_id: &str) -> usize {
        self.inner.lock().await.get(session_id).map_or(0, Vec::len)
    }

    /// Tells the clients of `session_id` that asked for it where the history stands as a turn
    /// starts (only the client `prompter` identifies, which sent the prompt) or ends (`None`:
    /// all of them). A client told of both has been sent everything up to `cursor`; one told
    /// only of the end has missed something and can ask for it.
    pub(crate) async fn checkpoint(
        &self,
        session_id: &str,
        prompter: Option<&ConnectionEpoch>,
        cursor: drift_core::HistoryCursor,
    ) {
        let turn = if prompter.is_some() { "started" } else { "ended" };
        let map = self.inner.lock().await;
        for entry in map.get(session_id).into_iter().flatten() {
            if !entry.epoch.checkpoints.load(Ordering::SeqCst)
                || prompter.is_some_and(|only| !Arc::ptr_eq(only, &entry.epoch))
            {
                continue;
            }
            if let Ok(notification) = agent_client_protocol::UntypedMessage::new(
                crate::session_history::SESSION_CHECKPOINT_METHOD,
                serde_json::json!({ "sessionId": session_id, "turn": turn, "cursor": cursor }),
            ) {
                let _ = entry.connection.send_notification(notification);
            }
        }
    }

    /// Whether the connection `epoch` identifies is registered for `session_id`: it loaded,
    /// resumed, prompted or attached to the session, and has not detached or closed since.
    pub(crate) async fn is_attached(&self, session_id: &str, epoch: &ConnectionEpoch) -> bool {
        self.inner
            .lock()
            .await
            .get(session_id)
            .is_some_and(|entries| entries.iter().any(|entry| Arc::ptr_eq(&entry.epoch, epoch)))
    }

    pub(crate) async fn remove_session(&self, session_id: &str) {
        if let Some(entries) = self.inner.lock().await.remove(session_id) {
            for entry in entries.iter().filter(|entry| entry.epoch.is_peer()) {
                if let Ok(notification) = agent_client_protocol::UntypedMessage::new(
                    SESSION_REVOKED_METHOD,
                    serde_json::json!({"sessionId":session_id,"reason":"closed"}),
                ) {
                    let _ = entry.connection.send_notification(notification);
                }
            }
        }
    }

    /// An explicitly attached observer must be the authenticated owner.
    /// An unclaimed in-memory session is accessible only in the anonymous
    /// local transport case. Do not claim it on behalf of an observer.
    fn can_observe(&self, session_id: &str, epoch: &ConnectionEpoch) -> bool {
        let principal = epoch.owner().map(str::to_string);
        match self.approvals.owner_of(session_id) {
            Some(owner) => owner == principal,
            None => self.shared_with(session_id, epoch),
        }
    }

    fn known_foreign(&self, session_id: &str, epoch: &ConnectionEpoch) -> bool {
        if epoch.is_trusted_local() {
            return false;
        }
        self.approvals.owner_of(session_id).is_some_and(|owner| owner.as_deref() != epoch.owner())
            || self
                .shared
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .get(session_id)
                .is_some_and(|owner| owner.as_deref() != epoch.owner())
    }

    /// The broker that routes approval prompts for this registry's sessions.
    pub(crate) fn approvals(&self) -> &crate::acp_permission::ApprovalBrokerHandle {
        &self.approvals
    }

    /// Makes `epoch`'s user the owner of `session_id`, unless it already has
    /// one. Called when a session is created, so its creator owns it from the
    /// first instant rather than whoever happens to attach first.
    pub(crate) fn claim(&self, session_id: &str, epoch: &ConnectionEpoch) -> bool {
        self.approvals.claim(session_id, &epoch.owner().map(str::to_string))
    }

    /// True when some connection that may answer for `session_id` is attached.
    /// What a background turn (a wakeup, a finished delegation) asks before
    /// building an interactive prompter: with nobody to ask there is no point
    /// in one, and the turn must fall back to its no-client behaviour.
    pub(crate) fn has_approver(&self, session_id: &str) -> bool {
        self.approvals.has_eligible(session_id)
    }

    /// Returns every connection currently attached to `session_id`, oldest
    /// first. Empty when no client has ever prompted this session, or every
    /// connection that once did has since closed. Use this for anything
    /// that should reach *every* attached client -- background-task
    /// completion notices, wakeup results -- not just one of them.
    pub(crate) async fn fanout(&self, session_id: &str) -> Vec<ConnectionTo<Client>> {
        let map = self.inner.lock().await;
        map.get(session_id)
            .map(|entries| entries.iter().map(|entry| entry.connection.clone()).collect())
            .unwrap_or_default()
    }

    /// Returns one connection currently attached to `session_id`, if any
    /// (the oldest still-open one, for determinism), for a caller that
    /// needs to bind a single request/response round-trip to exactly one
    /// client -- the permission prompter and client-tool invoker, where
    /// "ask every attached client" has no sensible meaning for a decision
    /// that must resolve to one answer. `None` when no client is attached.
    pub(crate) async fn pick_one(&self, session_id: &str) -> Option<ConnectionTo<Client>> {
        let map = self.inner.lock().await;
        map.get(session_id)
            .and_then(|entries| entries.iter().find(|entry| entry.interactive))
            .map(|entry| entry.connection.clone())
    }

    /// Removes every entry tagged with `epoch`, across every session,
    /// dropping a session's own list entirely once it becomes empty.
    /// Called by `acp_ws` when a WebSocket connection closes, so a
    /// long-lived process doesn't accumulate one zombie `ConnectionTo`
    /// handle per session ever prompted over that connection.
    pub(crate) async fn remove_epoch(&self, epoch: &ConnectionEpoch) {
        // First, so no approval is sent to a connection that is already gone.
        let mut map = self.inner.lock().await;
        epoch.closed.store(true, Ordering::SeqCst);
        self.approvals.detach(epoch.channel());
        let mut removed = 0usize;
        map.retain(|_, entries| {
            let before = entries.len();
            entries.retain(|entry| !Arc::ptr_eq(&entry.epoch, epoch));
            removed += before - entries.len();
            !entries.is_empty()
        });
        if removed > 0 {
            debug!(
                "Removed {removed} connection registry entr{} for a closed connection",
                if removed == 1 { "y" } else { "ies" },
            );
        }
    }
}

/// Sends `update` to every connection currently attached to `session_id`
/// (via [`ConnectionRegistry::fanout`]), not just whichever single
/// connection happens to be handling the request that produced it. Used
/// throughout `handle_prompt_request` for the turn's own live output
/// (slash-command replies, hook denials, streamed text, tool-call
/// announcements, the final response) so a session with more than one
/// attached client -- e.g. a `session/load`-only observer watching a turn
/// another connection is driving -- sees the same live activity every
/// attached client sees, not just the one connection that issued this
/// particular `session/prompt`. Best-effort per connection: one failed
/// send is logged and does not stop the others from receiving it.
pub(crate) async fn broadcast_session_update(
    state: &ServerState,
    session_id: &str,
    update: SessionUpdate,
) {
    let acp_session_id = SessionId::new(session_id.to_string());
    for connection in state.connections.fanout(session_id).await {
        let notification = SessionNotification::new(acp_session_id.clone(), update.clone());
        if let Err(e) = connection.send_notification(notification) {
            warn!("Failed to broadcast a session/update for session {}: {}", session_id, e);
        }
    }
}

/// A resolved permission/user prompter pair for one turn, built once per
/// `session/prompt` (or `schedule_wakeup` re-entry) and threaded through
/// `run_tool_calling_loop`. `None` in either slot means no interactive
/// channel is available for that concern.
type TurnPrompters =
    (Option<Arc<dyn drift_tools::PermissionPrompter>>, Option<Arc<dyn drift_tools::UserPrompter>>);

/// One client-side tool selected for the model's tool list by
/// [`AcpServer::plan_client_tools`]: the model-facing name/description/schema
/// plus the ACP wire method the invoker sends when the model calls it.
struct PlannedClientTool {
    tool_name: String,
    description: String,
    schema: schemars::Schema,
    wire_method: String,
}

/// Errors that can occur in the ACP server.
#[derive(Error, Debug)]
pub enum AcpServerError {
    /// ACP protocol error.
    #[error("ACP protocol error: {0}")]
    ProtocolError(#[from] AcpError),

    /// Provider error.
    #[error("Provider error: {0}")]
    ProviderError(#[from] drift_provider::DriftProviderError),

    /// Core error.
    #[error("Core error: {0}")]
    CoreError(#[from] drift_core::CoreError),

    /// Tool error.
    #[error("Tool error: {0}")]
    ToolError(String),

    /// Session not found.
    #[error("Session not found: {0}")]
    SessionNotFound(String),

    /// Serialization error.
    #[error("Serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),

    /// Invalid request.
    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    /// Internal error — a panic caught at the per-turn boundary so one bad
    /// turn can't take down the whole chat REPL / ACP server.
    #[error("Internal error: {0}")]
    Internal(String),
}

/// Renders a caught panic payload (`catch_unwind`'s `Box<dyn Any>`) as text.
/// `panic!("...")` payloads are `&str` or `String`; anything else has no
/// portable representation.
pub(crate) fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Result type for ACP server operations.
pub type AcpServerResult<T> = Result<T, AcpServerError>;

/// Shared state for the ACP server.
#[derive(Clone)]
pub struct ServerState {
    /// AI provider for text generation.
    pub provider: Arc<Mutex<dyn TextGenerator>>,
    /// Registry of available tools.
    pub tool_registry: Arc<ToolRegistry>,
    /// Manager for MCP client connections.
    pub mcp_client_manager: Arc<dyn McpClientProvider + Send + Sync>,
    /// Session manager with optional persistence.
    pub session_manager: SessionManager,
    /// ACP binding for script-to-client bidirectional messaging.
    pub acp_binding: AcpBinding,
    /// Optional workflow definition to use for all sessions.
    pub workflow_definition: Option<WorkflowDefinition>,
    /// Session ID to pre-restore before accepting ACP requests.
    pub preload_session_id: Option<String>,
    /// When true, the prompt path streams text/reasoning deltas over ACP.
    pub stream: bool,
    /// Reactive context-compaction policy for this server's provider.
    pub compaction: CompactionConfig,
    /// Provider's total context-window size in tokens, reported to ACP clients
    /// as the usage denominator (`UsageUpdate.size`). `0` when unknown.
    pub context_window: u64,
    /// Active prompt cancellation tokens, keyed by ACP session id. Populated
    /// while a prompt turn is in flight so `session/cancel` can abort it.
    pub cancellations: CancelRegistry,
    /// Live ACP connections, keyed by session id. Lets a background task
    /// started outside the request-handler scope (`schedule_wakeup`'s
    /// deferred re-prompt) push session updates to the right client once it
    /// fires, without needing to hold a `ConnectionTo<Client>` for the
    /// lifetime of the sleep. See [`ConnectionRegistry`].
    pub connections: ConnectionRegistry,
    /// Permission enforcement mode, gap-classification base policy, and
    /// per-session `*Always` overlays. `Default` is `enforce` with an empty
    /// base, preserving today's behavior.
    pub permissions: PermissionRuntime,
    /// System prompt for the active agent, injected as the first message of
    /// every freshly created session (workflow or not).
    pub system_prompt: String,
    /// Per-generation timeout. When `Some`, a single LLM generation that
    /// exceeds this duration is aborted as a *timeout* (not a user cancel):
    /// if the plan still has open items drift re-queries the model, otherwise
    /// the turn ends. `None` disables the timeout (generations run unbounded).
    pub turn_timeout: Option<Duration>,
    /// Model identifier this server currently generates with, surfaced at
    /// startup, in the ACP `initialize` response `_meta`, and in
    /// `/metadata`'s `_meta.model`. A shared, lockable handle (not a plain
    /// `String`) because ACP `_cc.leafai/provider/set` (`provider_set.rs`) replaces
    /// the active provider -- and therefore its model -- at runtime; without
    /// this, `state.model` would silently go stale after any `_cc.leafai/provider/set`
    /// call, always reporting the model the server started with rather than
    /// the one actually in use.
    pub model: Arc<tokio::sync::RwLock<String>>,
    /// The last 4 characters of the active provider's API key, for
    /// identifying *which* credential is in use (e.g. distinguishing two
    /// keys for the same provider) without ever exposing the key itself.
    /// `None` when the active provider has no key at all (e.g. a local
    /// Ollama endpoint) or the key is too short to usefully mask. Updated
    /// alongside `model` by ACP `_cc.leafai/provider/set` for the same staleness
    /// reason. Surfaced in `/metadata`'s `_meta.apiKeySuffix`.
    pub api_key_suffix: Arc<tokio::sync::RwLock<Option<String>>>,
    /// 4-scope memory system (global/user/project/session).
    pub memory: MemoryBinding,
    /// Serialized byte budget for a tool result kept inline in the
    /// conversation; larger results are spilled to disk and replaced by a
    /// metadata pointer. See [`ToolResultSpill`].
    pub tool_result_max_inline_bytes: usize,
    /// Merged project + global hook configuration, loaded once at startup.
    /// Empty (no-op) when neither `hooks.yaml` file exists or configures
    /// any events -- hooks are purely opt-in.
    pub hooks: drift_tools::hooks_config::HooksConfig,
    /// True for a provider whose thinking mode requires every replayed
    /// assistant message to carry a `reasoning_content` field -- even an
    /// empty one -- not just the turns that actually produced reasoning.
    /// Snapshotted at server construction from
    /// `DriftProviderConfig::effective_requires_reasoning_content()` --
    /// defaults to true only for DeepSeek (`provider_type` containing
    /// `"deepseek"`), but is configurable per-provider via
    /// `requires_reasoning_content:` in `config.yaml` (or
    /// `DriftProviderConfig::with_requires_reasoning_content` when building
    /// programmatically), in either direction. See
    /// [`AcpServer::create_assistant_tool_call_messages`]'s doc for why this
    /// exists: a turn with no reasoning still needs the field present, or
    /// DeepSeek rejects any later request replaying that turn with
    /// `400 "The reasoning_content in the thinking mode must be passed
    /// back to the API"` -- deterministically, on every retry, since the
    /// message stays malformed in history until compacted away or the
    /// session ends.
    pub requires_reasoning_content_field: bool,
    /// Model calls one user turn may make before pausing (`None` = unlimited). Resolved from the
    /// startup provider's config; see
    /// [`drift_provider::DriftProviderConfig::effective_max_generations_per_turn`].
    pub max_generations_per_turn: Option<u32>,
    /// The startup provider's configuration, kept so `session/set_model` can rebuild the same
    /// provider (type, credential, address) around a different model. `None` where no config
    /// exists to rebuild from, which makes `session/set_model` answer with an error.
    pub provider_config: Option<Arc<DriftProviderConfig>>,
    /// Default wall-clock timeout applied to every tool/MCP call in the ACP
    /// tool-calling loop (`config.rs`'s `tool_timeout_seconds`, default 30s).
    /// This is a floor, not a hard cap -- see
    /// [`AcpServer::effective_tool_timeout`] for how a call's own requested
    /// timeout (e.g. `shell_exec`'s `timeout_secs`) can extend it.
    pub default_tool_timeout: Duration,
    /// The connected client's advertised capabilities, captured from the
    /// `initialize` request. Gates which canonical client-side tools
    /// (`fs_read_text_file`, `fs_write_text_file`, `terminal_*`) are
    /// surfaced to the model -- only those whose capability the client
    /// advertised, so the model never wastes a call on a request the client
    /// would reject. `None` until an `initialize` arrives (e.g. chat mode,
    /// or tests) -- treated as "no client-side capabilities".
    pub client_capabilities: Arc<tokio::sync::RwLock<Option<ClientCapabilities>>>,
    /// Arbitrary client-defined extension tools declared in the
    /// `initialize` request's `clientCapabilities._meta.clientTools` array
    /// (falling back to the request's own top-level `_meta.clientTools` --
    /// see `handle_initialize`'s doc for why both are checked). Names all
    /// start with `_`, ACP's extension-method namespace. Surfaced to the
    /// model alongside the canonical client tools and invoked via
    /// `ExtRequest`.
    pub client_ext_tools: Arc<tokio::sync::RwLock<Vec<drift_tools::ClientExtTool>>>,
    /// Live recurring `schedule_wakeup` chains per session, so a repeated
    /// recurring call with the same interval merges into the existing chain
    /// (unioning prompts when they differ) instead of stacking a parallel
    /// infinite chain. See [`ActiveRecurringWakeup`].
    pub(crate) active_wakeups: ActiveWakeupRegistry,
    /// Per-session provider overrides installed by ACP `_cc.leafai/provider/set`
    /// (`provider_set.rs`), keyed by session id. `_cc.leafai/provider/set` is
    /// exclusively session-scoped -- like `session/prompt`/`session/cancel`/
    /// `session/set_mode`, its request carries the target `sessionId`
    /// explicitly, since the server has no other way to know which session
    /// among possibly several open ones a raw ACP extension-method request
    /// concerns. A session with no entry here falls back to the server's
    /// startup default (`provider`/`model`/`api_key_suffix` above); every
    /// text-generation call site resolves through
    /// [`AcpServer::effective_provider`] rather than reading `state.provider`
    /// directly, so a switch for one session never affects any other.
    pub(crate) provider_overrides: ProviderOverrides,
    /// The parsed `config.yaml` this server started with, retained so a
    /// runtime code path can resolve a *named* `providers:` entry into a
    /// [`drift_provider::DriftProviderConfig`] after startup -- currently
    /// only the `delegate` tool, which accepts an optional `provider` name
    /// and resolves it via
    /// [`crate::config::DriftConfig::build_provider_config_for_named_provider`],
    /// the same function process startup itself uses. `Arc` because this is
    /// shared, read-only config data with no need for interior mutability
    /// (unlike `provider_overrides`, nothing installs a *new* named
    /// provider at runtime -- only `config.yaml` entries are ever named).
    pub(crate) config: Arc<crate::config::DriftConfig>,
    /// Resolved `PATH` override from `config.yaml`'s `path` setting, cached
    /// once at startup and propagated to `SessionContext`, hooks, and shell
    /// escapes.
    pub(crate) resolved_path: Option<std::ffi::OsString>,
}

impl ServerState {
    /// The active agent's system prompt as a new session should start with it: the agent's own text,
    /// plus the section that tells the model about `code_exec`, but only when that tool is offered
    /// (`code_mode`), so a prompt never points at a tool the model does not have.
    pub(crate) fn base_system_prompt(&self) -> String {
        if self.config.code_mode_enabled() {
            drift_tools::with_code_exec_guidance(&self.system_prompt)
        } else {
            self.system_prompt.clone()
        }
    }
}

/// One session's `_cc.leafai/provider/set`-installed override: the swapped-in
/// provider plus the model/key-suffix metadata `/metadata` and
/// `session/load`'s `_meta` report for that session while the override is
/// active.
#[derive(Clone)]
pub(crate) struct SessionProviderOverride {
    pub provider: Arc<Mutex<dyn TextGenerator>>,
    pub model: String,
    pub api_key_suffix: Option<String>,
    /// This override's OWN `effective_requires_reasoning_content()` value
    /// (from the overriding provider's own config -- explicit
    /// `requires_reasoning_content:` if set, else the provider-type
    /// default), not the server's startup default. Without this, a
    /// session whose provider was switched (`_cc.leafai/provider/set`, or the
    /// `delegate` tool's own `provider` argument) to a different provider
    /// type than the server started with kept using the STARTUP
    /// provider's requirement when shaping replayed assistant/tool-call
    /// history -- e.g. a server started against a DeepSeek default
    /// (`requires_reasoning_content: true`) delegating to an Anthropic
    /// provider would shape that delegation's history as if Anthropic
    /// also required the field, corrupting it and failing later requests
    /// with an HTTP 400. See
    /// [`AcpServer::effective_requires_reasoning_content`] for the actual
    /// per-session resolution this field exists to support.
    pub requires_reasoning_content: bool,
    /// This override's own per-turn model-call ceiling; see
    /// [`ServerState::max_generations_per_turn`].
    pub max_generations_per_turn: Option<u32>,
    /// The configuration this override's provider was built from, so `session/set_model` can
    /// change only the model and keep everything else.
    pub config: Arc<DriftProviderConfig>,
}

/// Map of session id -> that session's `_cc.leafai/provider/set` override, if any.
pub(crate) type ProviderOverrides = Arc<Mutex<HashMap<String, SessionProviderOverride>>>;

/// Extracts text content from a list of ContentBlocks.
pub(crate) fn extract_text_from_prompt(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text_content) => Some(text_content.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

// Inline attachments are bounded before queue admission. Do not resolve
// client-provided URIs to server files or network resources.
const MAX_ATTACHMENTS: usize = 8;
const MAX_ATTACHMENT_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ATTACHMENT_TEXT_BYTES: usize = 256 * 1024;
const MAX_ATTACHMENT_WIRE_BYTES: usize = 8 * 1024 * 1024;

fn validate_attachments(blocks: &[ContentBlock]) -> Result<(), String> {
    use agent_client_protocol::schema::v1::EmbeddedResourceResource;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let mut count = 0;
    let mut total = 0usize;
    for block in blocks {
        let size = match block {
            ContentBlock::Text(_) => continue,
            ContentBlock::Image(image) => {
                if !matches!(
                    image.mime_type.as_str(),
                    "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                ) || image.data.len() > MAX_ATTACHMENT_IMAGE_BYTES.div_ceil(3) * 4
                {
                    return Err("unsupported image format or image exceeds 4 MiB".into());
                }
                let bytes = STANDARD.decode(&image.data).map_err(|_| "invalid base64 image")?;
                let valid = match image.mime_type.as_str() {
                    "image/png" => bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                    "image/jpeg" => bytes.starts_with(&[0xff, 0xd8, 0xff]),
                    "image/webp" => bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP"),
                    "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
                    _ => false,
                };
                if !valid
                    || bytes.len() > MAX_ATTACHMENT_IMAGE_BYTES
                    || drift_tools::validate_and_cap_tool_media(
                        &image.data,
                        &image.mime_type,
                        MAX_ATTACHMENT_IMAGE_BYTES,
                        drift_tools::DEFAULT_MAX_DIMENSION_PX,
                    )
                    .is_none()
                {
                    return Err("invalid image payload".into());
                }
                image.data.len()
            }
            ContentBlock::Resource(resource) => match &resource.resource {
                EmbeddedResourceResource::TextResourceContents(text) => {
                    if text.text.len() > MAX_ATTACHMENT_TEXT_BYTES
                        || text.uri.len() > 1024
                        || text.text.contains('\0')
                    {
                        return Err(
                            "embedded text attachment exceeds 256 KiB or contains invalid data"
                                .into(),
                        );
                    }
                    text.text.len() + text.uri.len()
                }
                _ => return Err(
                    "binary embedded resources are not supported; attach an image or UTF-8 text"
                        .into(),
                ),
            },
            // Keep legacy audio ingestion available to native clients, but
            // don't advertise unsupported audio as a browser feature.
            ContentBlock::Audio(audio) => {
                if audio.data.len() > MAX_ATTACHMENT_IMAGE_BYTES.div_ceil(3) * 4
                    || STANDARD.decode(&audio.data).is_err()
                {
                    return Err("invalid or oversized audio attachment".into());
                }
                audio.data.len()
            }
            _ => return Err("resource references are not fetched; provide inline content".into()),
        };
        count += 1;
        total = total.saturating_add(size);
        if count > MAX_ATTACHMENTS || total > MAX_ATTACHMENT_WIRE_BYTES {
            return Err("attachment limit: 8 files and 8 MiB encoded payload per prompt".into());
        }
    }
    Ok(())
}

fn attachment_text(blocks: &[ContentBlock]) -> String {
    use agent_client_protocol::schema::v1::EmbeddedResourceResource;
    let mut content = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Resource(resource) => {
                if let EmbeddedResourceResource::TextResourceContents(text) = &resource.resource {
                    content.push(format!(
                        "Attached text resource: {}\n---\n{}\n---",
                        text.uri, text.text
                    ));
                }
            }
            ContentBlock::Image(image) => content.push(format!(
                "[Attached image: {}]",
                image.uri.as_deref().unwrap_or(&image.mime_type)
            )),
            ContentBlock::Audio(audio) => {
                content.push(format!("[Attached audio: {}]", audio.mime_type))
            }
            _ => {}
        }
    }
    content.join("\n\n")
}

fn has_attachments(blocks: &[ContentBlock]) -> bool {
    blocks.iter().any(|block| !matches!(block, ContentBlock::Text(_)))
}

/// Extracts media attachments (images, audio) from a list of ContentBlocks,
/// for a client that pastes/attaches a file directly into a `session/prompt`
/// (e.g. a screenshot) rather than the model reading one via a tool. Only
/// `ContentBlock::Image`/`Audio` carry inline base64 data ACP-side;
/// `ResourceLink`/`Resource` (references to content the agent would have to
/// fetch separately) are out of scope for this pass.
///
/// Images are capped to the same byte-size and pixel-dimension limits
/// `media_read` applies (see `drift_tools::cap_media_content`) -- unlike a
/// model-invoked tool call, a client attachment never passes through that
/// tool at all, so without this an oversized/overwide screenshot pasted
/// directly into a prompt reaches the provider unmodified and can be
/// rejected outright (e.g. Anthropic's 2000px-per-dimension cap on
/// multi-image requests).
fn extract_media_from_prompt(blocks: &[ContentBlock]) -> Vec<aisdk::core::messages::MediaContent> {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image(img) => {
                let (data, mime_type) = drift_tools::cap_media_content(
                    &img.data,
                    &img.mime_type,
                    drift_tools::DEFAULT_MAX_BYTES,
                    drift_tools::DEFAULT_MAX_DIMENSION_PX,
                );
                Some(aisdk::core::messages::MediaContent::new(data, mime_type))
            }
            ContentBlock::Audio(audio) => Some(aisdk::core::messages::MediaContent::new(
                audio.data.clone(),
                audio.mime_type.clone(),
            )),
            _ => None,
        })
        .collect()
}

/// Builds a compact project layout tree of `dir` for the system prompt, so
/// the LLM knows the file structure without probing.
///
/// `dir` must be the *session's* working directory, never the agent
/// process's `std::env::current_dir()`: one resident process serves
/// sessions opened on different projects, and a layout taken from the
/// process cwd would describe whichever directory the server happened to
/// start in. See [`session_project_layout`].
pub(crate) fn project_layout(dir: &std::path::Path) -> String {
    let mut lines =
        vec!["<project_layout>".to_string(), format!("Working directory: {}", dir.display())];
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut dirs: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        dirs.sort_by_key(|e| e.file_name());
        for entry in dirs {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "target" {
                continue;
            }
            let prefix = if entry.path().is_dir() { "📁 " } else { "📄 " };
            lines.push(format!("{prefix}{name}"));
        }
    }
    lines.push("</project_layout>".to_string());
    lines.join("\n")
}

/// [`project_layout`] for `session_id`'s own working directory, falling
/// back to the process cwd only when the session has none recorded (a
/// session restored from a pre-cwd `metadata.json`, or a unit-test
/// session created without one).
pub(crate) async fn session_project_layout(
    state: &ServerState,
    session_id: &DriftSessionId,
) -> String {
    let session_cwd = state.session_manager.get_session(session_id).await.ok().and_then(|s| s.cwd);
    let dir = session_cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    project_layout(&dir)
}

/// Creates a Text ContentBlock from a string.
pub(crate) fn create_text_content_block(text: String) -> ContentBlock {
    ContentBlock::Text(TextContent::new(text))
}

/// Aborts the spawned tool tasks it holds when it is dropped.
///
/// Dropping a `JoinHandle` only detaches its task. A turn that is cancelled drops the future
/// awaiting its tool calls, so without this the calls would carry on in the background; aborting
/// them drops each task's future, which raises its cancel flag and stops a blocking tool.
struct AbortOnDrop(Vec<tokio::task::AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
}

/// What the user is told when a turn stops at its model-call budget. Every call resends the whole
/// conversation, so a long tool loop is the fastest way through a subscription's quota.
fn generation_budget_message(limit: u32) -> String {
    format!(
        "Paused after {limit} model calls in this turn to protect your quota. Send any message \
         (for example \"continue\") to carry on, or raise `max_generations_per_turn` for this \
         provider in config.yaml (0 removes the limit)."
    )
}

/// One-shot prompt sent when a no-tool-call turn ends with open plan items
/// and the user has explicitly configured `/nudge plan-not-empty-once`.
/// Disabled by default -- never sent unless that nudge is set. Phrased to
/// let a model that's genuinely waiting on the user say so explicitly,
/// rather than assuming it simply lost track of the plan.
/// Appended, when needed, before a background-completion follow-up turn so the history ends with a
/// user message (see `AcpServer::ensure_history_ends_with_user`).
pub(crate) const BACKGROUND_REPORT_REMINDER: &str = "(A background task finished while you were \
     answering; its report is in the conversation above. Please act on it.)";

pub(crate) const DEFAULT_PLAN_CONTINUATION_PROMPT: &str = "You have open plan items remaining. If you're intentionally waiting for \
     user input or a decision, say so explicitly; otherwise continue working \
     through the plan.";

/// Backoff before a `{429}`-nudge retry: 1s, 2s, then 4s for every retry
/// after that (base 2, capped at 4s). `consecutive` is the number of
/// consecutive HTTP 429 rejections observed so far, starting at 1.
pub(crate) fn rate_limit_backoff(consecutive: u32) -> Duration {
    let secs = 2u64.saturating_pow(consecutive.saturating_sub(1)).min(4);
    Duration::from_secs(secs)
}

/// Backoff before an automatic transient-failure retry: 250ms, 500ms, then
/// 1s (base 2, capped at 1s). `consecutive` is the number of consecutive
/// transient failures so far, starting at 1.
///
/// Much shorter than [`rate_limit_backoff`] on purpose: a 429 means "you
/// are sending too fast", so waiting is the remedy, whereas a transient
/// 5xx/mid-stream-400 is a one-off hiccup where the only cost of waiting
/// is user-visible latency.
pub(crate) fn transient_backoff(consecutive: u32) -> Duration {
    let millis = 250u64.saturating_mul(2u64.saturating_pow(consecutive.saturating_sub(1)));
    Duration::from_millis(millis.min(1000))
}

/// Maps a provider tool name to an ACP [`ToolKind`](AcpToolKind) so clients can
/// pick an appropriate icon. Falls back to `Other` for unrecognized names.
pub(crate) fn map_tool_kind(name: &str) -> AcpToolKind {
    let n = name.to_lowercase();
    if n.contains("read") || n.contains("cat") || n.contains("view") {
        AcpToolKind::Read
    } else if n.contains("write")
        || n.contains("edit")
        || n.contains("create")
        || n.contains("append")
    {
        AcpToolKind::Edit
    } else if n.contains("delete") || n.contains("remove") || n.contains("rm") {
        AcpToolKind::Delete
    } else if n.contains("move") || n.contains("rename") {
        AcpToolKind::Move
    } else if n.contains("search") || n.contains("grep") || n.contains("find") || n.contains("glob")
    {
        AcpToolKind::Search
    } else if n.contains("exec")
        || n.contains("run")
        || n.contains("bash")
        || n.contains("shell")
        || n.contains("command")
    {
        AcpToolKind::Execute
    } else if n.contains("fetch") || n.contains("http") || n.contains("web") || n.contains("curl") {
        AcpToolKind::Fetch
    } else {
        AcpToolKind::Other
    }
}

/// Derives a stable ACP tool-call id. Uses the provider-assigned id when
/// present, otherwise falls back to the tool name so the `tool_call_update`
/// can still correlate with its originating `tool_call`.
pub(crate) fn acp_tool_call_id(id: &Option<String>, name: &str) -> ToolCallId {
    ToolCallId::new(id.clone().unwrap_or_else(|| name.to_string()))
}

/// Renders a tool result value as display text for a tool-call content block.
/// Asks the model to go on after its text was cut off at the output token limit.
const TRUNCATED_TEXT_NOTICE: &str = "[drift] Your last response was cut off at the output token \
    limit. Continue from where it stopped: do not repeat what you already wrote, think briefly, \
    and if work remains, do it now in small steps.";

/// Tells the model its last response was discarded at the output token limit.
fn output_limit_notice(detail: &str) -> String {
    format!(
        "[drift] Your last response reached the output token limit and was discarded: {detail}. \
         None of its tool calls ran. Do not repeat it at the same length. Think briefly, and \
         build large files in parts: write the first part with `file_write`, then add the rest \
         with several `file_append` calls, each in a separate response."
    )
}

/// Marks a replayed message chunk with when its message was recorded.
fn stamped(mut update: SessionUpdate, at: Option<&chrono::DateTime<chrono::Utc>>) -> SessionUpdate {
    if let (
        Some(at),
        SessionUpdate::UserMessageChunk(chunk)
        | SessionUpdate::AgentMessageChunk(chunk)
        | SessionUpdate::AgentThoughtChunk(chunk),
    ) = (at, &mut update)
    {
        chunk.meta.get_or_insert_default().insert(
            crate::session_history::TIMESTAMP_META_KEY.to_string(),
            serde_json::Value::String(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
        );
    }
    update
}

/// Adds `notice` to a tool result's content so it reaches the model with
/// that result: as a `drift_notice` field on an object, or by wrapping any
/// other JSON value as `{ "result": <value>, "drift_notice": notice }`.
fn attach_notice(content: &mut serde_json::Value, notice: &str) {
    match content.as_object_mut() {
        Some(obj) => {
            obj.insert("drift_notice".into(), serde_json::Value::String(notice.into()));
        }
        None => {
            let inner = std::mem::take(content);
            *content = serde_json::json!({ "result": inner, "drift_notice": notice });
        }
    }
}

fn tool_result_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// How long a background run may take: the `timeout_secs` the call asks for (a background run may
/// be given more than the default), else the default. There is no unlimited setting.
fn background_timeout(arguments: &serde_json::Value) -> Duration {
    let asked = arguments.get("timeout_secs").and_then(|v| v.as_u64()).filter(|&s| s > 0);
    Duration::from_secs(asked.unwrap_or(drift_tools::MAX_SECONDS))
}

/// The one-line description `/task` shows for a background exec task.
fn background_description(tool: &str, arguments: &serde_json::Value) -> String {
    let what = match tool {
        "shell_exec" => arguments.get("command").and_then(|v| v.as_str()).unwrap_or("?"),
        _ => arguments.get("source").and_then(|v| v.as_str()).unwrap_or("?"),
    };
    let one_line: String = what.split_whitespace().collect::<Vec<_>>().join(" ");
    let shown: String = one_line.chars().take(80).collect();
    let more = if one_line.chars().count() > 80 { "..." } else { "" };
    format!("{tool}: {shown}{more}")
}

/// The text a finished tool result contributes to a background report: a command's stdout and
/// stderr, nothing for a tool whose result carries no output.
fn background_output_text(value: &serde_json::Value) -> String {
    let part = |key: &str| value.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_string();
    let (stdout, stderr) = (part("stdout"), part("stderr"));
    match (stdout.is_empty(), stderr.is_empty()) {
        (_, true) => stdout,
        (true, false) => stderr,
        (false, false) => format!("{stdout}\n{stderr}"),
    }
}

/// Builds the error text for a permission-denied tool result. When the user
/// supplied a reason (via the permission response `_meta`), it is quoted so the
/// model can adapt. `always` distinguishes a permanent denial (`Reject
/// always`, cached in the session overlay so retrying is pointless) from a
/// one-off `Reject once` (not cached — an otherwise-identical later call
/// could still be approved). Only the `always` messages tell the model not
/// to retry the exact operation; a `Reject once` never claims that, since
/// it isn't true.
fn permission_denied_message(tool: &str, reason: Option<&str>, always: bool) -> String {
    match (reason, always) {
        (Some(reason), true) => format!(
            "permission denied for tool '{tool}' by user: \"{reason}\". \
             This permission is now denied for the rest of the session — do not \
             retry this exact operation; adjust your approach based on the user's reason \
             (a different target or a different tool may still be fine)."
        ),
        (Some(reason), false) => format!(
            "permission denied for tool '{tool}' by user this time: \"{reason}\". \
             This is a one-time denial, not a permanent block — adjust your approach \
             based on the user's reason before deciding whether to ask again."
        ),
        (None, true) => format!(
            "permission denied for tool '{tool}' by user, permanently for the rest of \
             this session. Do not retry this exact operation; reconsider your approach \
             (a different target or a different tool may still be fine)."
        ),
        (None, false) => format!(
            "permission denied for tool '{tool}' by user for this call only — not a \
             permanent block. Reconsider your approach before asking for this again."
        ),
    }
}

/// Builds the error text for a tool call blocked by a `PreToolUse` hook.
/// Mirrors [`permission_denied_message`]'s "adapt, don't retry" framing so
/// the model treats a hook veto the same way it treats a user's permanent
/// denial, without conflating the two message shapes (a hook block is never
/// described as coming "from the user").
fn hook_denied_message(tool: &str, reason: &str) -> String {
    format!(
        "tool '{tool}' was blocked by a pre-tool-use hook: \"{reason}\". \
         Do not retry this exact operation; reconsider your approach based on \
         the hook's reason (a different target or a different tool may still be fine)."
    )
}

/// Builds the JSON payload sent to `PreToolUse` hooks on stdin: the common
/// fields every event carries (`session_id`, `cwd`, `hook_event_name`) plus
/// the per-event fields Claude Code documents for `PreToolUse`
/// (`tool_name`, `tool_input`, `tool_use_id`).
fn pre_tool_use_input(
    ctx: &SessionContext,
    tool_name: &str,
    tool_input: &serde_json::Value,
    tool_use_id: &Option<String>,
) -> serde_json::Value {
    serde_json::json!({
        "session_id": ctx.session_id.0,
        "cwd": ctx.cwd.to_string_lossy(),
        "hook_event_name": HookEvent::PreToolUse.as_str(),
        "tool_name": tool_name,
        "tool_input": tool_input,
        "tool_use_id": tool_use_id,
    })
}

/// Runs the configured `PostToolUse` hooks for a completed (successful or
/// failed) tool call and folds any `additional_context` they return into the
/// result's content before it goes back to the model. A hook `deny`/`ask`
/// decision has no effect here -- `PostToolUse` fires after the call has
/// already executed, so there is nothing left to block; only
/// `additional_context` is meaningful post-hoc.
async fn run_post_tool_use_hook(
    hooks: &drift_tools::hooks_config::HooksConfig,
    ctx: &SessionContext,
    tool_input: &serde_json::Value,
    result: ToolResult,
) -> ToolResult {
    let input = serde_json::json!({
        "session_id": ctx.session_id.0,
        "cwd": ctx.cwd.to_string_lossy(),
        "hook_event_name": HookEvent::PostToolUse.as_str(),
        "tool_name": result.name,
        "tool_input": tool_input,
        "tool_use_id": result.id,
        "tool_response": result.content,
        "is_error": result.is_error,
    });
    let outcome = drift_tools::hooks_engine::run_hooks_with_path(
        hooks,
        HookEvent::PostToolUse,
        &result.name,
        &input,
        ctx.path_override.as_deref(),
    )
    .await;
    if outcome.additional_context.is_empty() {
        return result;
    }
    let extra = outcome.additional_context.join("\n");
    let content = match result.content {
        serde_json::Value::String(s) => {
            serde_json::Value::String(format!("{s}\n\n[hook context]\n{extra}"))
        }
        other => serde_json::json!({
            "result": other,
            "hook_context": extra,
        }),
    };
    ToolResult { content, ..result }
}

/// Builds the JSON payload sent to `SessionStart`/`SessionEnd`/
/// `UserPromptSubmit`/`Stop` hooks: the common fields every event carries.
/// These four events have no matcher concept (unlike `PreToolUse`/
/// `PostToolUse`'s tool name), so `run_hooks` is always called for them with
/// an empty matcher target, and per-event extra fields are merged in by the
/// caller via `extra`.
fn lifecycle_hook_input(
    session_id: &DriftSessionId,
    cwd: &std::path::Path,
    event: HookEvent,
    extra: serde_json::Value,
) -> serde_json::Value {
    let mut input = serde_json::json!({
        "session_id": session_id.0,
        "cwd": cwd.to_string_lossy(),
        "hook_event_name": event.as_str(),
    });
    if let (Some(obj), Some(extra_obj)) = (input.as_object_mut(), extra.as_object()) {
        obj.extend(extra_obj.clone());
    }
    input
}

/// Fires `SessionStart` hooks for `session_id`, best-effort: failures and
/// non-`None` decisions are logged but never block session creation/restore
/// (unlike `PreToolUse`, there is no tool call here to deny -- a session
/// simply starting is not an action a hook can veto in v1).
pub(crate) async fn run_session_start_hook(
    hooks: &drift_tools::hooks_config::HooksConfig,
    session_id: &DriftSessionId,
    source: &str,
) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let input = lifecycle_hook_input(
        session_id,
        &cwd,
        HookEvent::SessionStart,
        serde_json::json!({ "source": source }),
    );
    let outcome = run_hooks(hooks, HookEvent::SessionStart, "", &input).await;
    if !matches!(outcome.decision, HookDecision::None) {
        tracing::debug!(
            "SessionStart hook returned {:?} for session {} (source={}); \
             SessionStart decisions are informational only in v1",
            outcome.decision,
            session_id.0,
            source
        );
    }
}

/// Fires `SessionEnd` hooks for `session_id`, best-effort: same
/// no-veto-power rationale as [`run_session_start_hook`] -- a session is
/// already closing by the time this runs.
pub(crate) async fn run_session_end_hook(
    hooks: &drift_tools::hooks_config::HooksConfig,
    session_id: &DriftSessionId,
    reason: &str,
) {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let input = lifecycle_hook_input(
        session_id,
        &cwd,
        HookEvent::SessionEnd,
        serde_json::json!({ "reason": reason }),
    );
    run_hooks(hooks, HookEvent::SessionEnd, "", &input).await;
}

/// Fires `UserPromptSubmit` hooks before a prompt is added to the session's
/// history. Unlike `SessionStart`/`SessionEnd`, this *can* veto: a `Deny`
/// decision blocks the turn from ever starting (mirrors `PreToolUse`'s
/// blocking contract, applied to the user's message instead of a tool
/// call), returning the hook's reason as the turn's reply text. Any
/// `additional_context` is appended to the prompt text before it is used,
/// so hooks can inject context (e.g. current git branch, active ticket)
/// without the model needing to call a tool for it.
pub(crate) async fn run_user_prompt_submit_hook(
    hooks: &drift_tools::hooks_config::HooksConfig,
    session_id: &DriftSessionId,
    cwd: &std::path::Path,
    prompt: &str,
) -> Result<String, String> {
    let input = lifecycle_hook_input(
        session_id,
        cwd,
        HookEvent::UserPromptSubmit,
        serde_json::json!({ "prompt": prompt }),
    );
    let outcome = run_hooks(hooks, HookEvent::UserPromptSubmit, "", &input).await;
    if let HookDecision::Deny { reason } = outcome.decision {
        return Err(format!("prompt blocked by a user-prompt-submit hook: \"{reason}\""));
    }
    if outcome.additional_context.is_empty() {
        return Ok(prompt.to_string());
    }
    let extra = outcome.additional_context.join("\n");
    Ok(format!("{prompt}\n\n[hook context]\n{extra}"))
}

/// Fires `Stop` hooks when a turn would otherwise end (no more tool calls
/// queued). A `Deny` decision (mirrors Claude Code's exit-2/`block`
/// contract) means "don't stop yet": the caller should keep the turn going
/// by re-querying with the hook's reason as a fresh user message, the same
/// continuation mechanism `/nudge plan-not-empty` uses. Returns `Some(reason)`
/// to continue, `None` to let the turn end normally.
async fn run_stop_hook(
    hooks: &drift_tools::hooks_config::HooksConfig,
    session_id: &DriftSessionId,
) -> Option<String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let input = lifecycle_hook_input(session_id, &cwd, HookEvent::Stop, serde_json::json!({}));
    let outcome = run_hooks(hooks, HookEvent::Stop, "", &input).await;
    match outcome.decision {
        HookDecision::Deny { reason } => Some(reason),
        _ => None,
    }
}

/// Builds a `_meta` map carrying the tool's raw name under `toolName`. ACP's
/// `ToolCall`/`ToolCallUpdate` only has a human-oriented `title` (which
/// `send_tool_call_started`/`send_tool_call_completed` set to the same
/// string) -- there is no dedicated structured field for the original,
/// machine-stable tool name, so clients that need to key off it exactly
/// (rather than parse `title`) can read it from `_meta` instead.
pub(crate) fn tool_call_meta(name: &str) -> serde_json::Map<String, serde_json::Value> {
    let mut meta = serde_json::Map::new();
    meta.insert("toolName".into(), name.into());
    meta
}

/// Emits a `tool_call` session update announcing the start of a tool
/// invocation. No-op when no notification sink is wired.
fn send_tool_call_started(
    session_id: &DriftSessionId,
    tc: &ToolCall,
    sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
) {
    send_tool_call_started_under(session_id, tc, None, sink);
}

/// How many messages of a history are rendered between pauses that let other requests run.
const REPLAY_YIELD_EVERY: usize = 64;

/// A call a `code_exec` script made, as read back from the trajectory for replay.
struct ReplayedScriptCall {
    tool_name: String,
    tool_call_id: String,
    input: serde_json::Value,
    outcome: Option<ReplayedOutcome>,
}

struct ReplayedOutcome {
    output: serde_json::Value,
    error: Option<String>,
}

/// `_meta` key naming the `code_exec` call a nested tool call was made from.
pub(crate) const PARENT_TOOL_CALL_META_KEY: &str = "parentToolCallId";

/// Like [`send_tool_call_started`], for a call a `code_exec` script made: `parent` is the script's
/// own tool-call id, carried in `_meta` so a client can show the call nested under it.
pub(crate) fn send_tool_call_started_under(
    session_id: &DriftSessionId,
    tc: &ToolCall,
    parent: Option<&str>,
    sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
) {
    let Some(sink) = sink else { return };
    let mut meta = tool_call_meta(&tc.name);
    if let Some(parent) = parent {
        meta.insert(PARENT_TOOL_CALL_META_KEY.into(), parent.into());
    }
    let acp_call = AcpToolCall::new(acp_tool_call_id(&tc.id, &tc.name), tc.name.clone())
        .kind(map_tool_kind(&tc.name))
        .status(ToolCallStatus::InProgress)
        .raw_input(tc.arguments.clone())
        .meta(meta);
    let notification = SessionNotification::new(
        SessionId::new(session_id.0.clone()),
        SessionUpdate::ToolCall(acp_call),
    );
    let _ = sink.send(notification);
}

/// Emits a `tool_call_update` session update reporting the outcome of a tool
/// invocation. No-op when no notification sink is wired.
///
/// `change` is the file change the call made, if it made one. It is shown
/// *beside* the result text -- a `diff` content block ahead of it, or `_meta`
/// naming the sizes when the change was too large to send -- and never alters
/// `raw_output`, which is what the model was given.
fn send_tool_call_completed(
    session_id: &DriftSessionId,
    result: &ToolResult,
    change: Option<&drift_tools::ChangeReport>,
    sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
) {
    send_tool_call_completed_under(session_id, result, change, None, sink);
}

/// Like [`send_tool_call_completed`], for a call a `code_exec` script made.
pub(crate) fn send_tool_call_completed_under(
    session_id: &DriftSessionId,
    result: &ToolResult,
    change: Option<&drift_tools::ChangeReport>,
    parent: Option<&str>,
    sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
) {
    let Some(sink) = sink else { return };
    let mut update = completed_tool_call_update(result, change);
    if let Some(parent) = parent {
        let mut meta = update.meta.take().unwrap_or_default();
        meta.insert(PARENT_TOOL_CALL_META_KEY.into(), parent.into());
        update = update.meta(meta);
    }
    let notification = SessionNotification::new(
        SessionId::new(session_id.0.clone()),
        SessionUpdate::ToolCallUpdate(update),
    );
    let _ = sink.send(notification);
}

/// Builds the completed `tool_call_update` for `result`; see
/// [`send_tool_call_completed`].
fn completed_tool_call_update(
    result: &ToolResult,
    change: Option<&drift_tools::ChangeReport>,
) -> ToolCallUpdate {
    let status = if result.is_error { ToolCallStatus::Failed } else { ToolCallStatus::Completed };
    let mut content = Vec::with_capacity(2);
    // A failed call changed nothing, so a diff on it would be a lie.
    let change = change.filter(|_| !result.is_error);
    if let Some(diff) = change.and_then(crate::tool_diff::diff_content) {
        content.push(diff);
    }
    content.push(ToolCallContent::Content(AcpContent::new(create_text_content_block(
        tool_result_text(&result.content),
    ))));
    let fields = ToolCallUpdateFields::new()
        .status(status)
        .title(result.name.clone())
        .content(content)
        .raw_output(result.content.clone());
    let mut meta = tool_call_meta(&result.name);
    if let Some(extra) = change.and_then(crate::tool_diff::diff_meta) {
        meta.extend(extra);
    }
    ToolCallUpdate::new(acp_tool_call_id(&result.id, &result.name), fields).meta(meta)
}

/// Emits a `session_info_update` session update reporting a new title for
/// `session_id`, in response to the `session_info_update` tool. No-op when no
/// notification sink is wired (e.g. a workflow step with no live ACP
/// connection) -- the persisted metadata write in the caller still applies
/// either way, so the title is not lost, just not announced live.
fn send_session_info_update(
    session_id: &DriftSessionId,
    title: &str,
    sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
) {
    let Some(sink) = sink else { return };
    let notification = SessionNotification::new(
        SessionId::new(session_id.0.clone()),
        SessionUpdate::SessionInfoUpdate(SessionInfoUpdate::new().title(title.to_string())),
    );
    let _ = sink.send(notification);
}

/// Pause after each pass through the MCP connecting queue before the next
/// pass — also the idle sleep while the queue is empty. Doubles as the
/// config-file mtime check cadence.
const MCP_QUEUE_PAUSE: Duration = Duration::from_secs(1);

/// Maximum time a single MCP server connect attempt may take before it is
/// abandoned and the server stays on the connecting queue. Applies to both
/// reconcile-time connects and queue retries.
const MCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Reconcile state owned by the MCP config polling task.
///
/// Tracks the last-seen modification times of the project and global config
/// files (for a cheap early-out), the set of config-sourced servers this
/// poller currently manages, and the "connecting queue" of servers whose
/// last connect attempt failed. ACP-session-provided servers are never
/// recorded here, so reconciliation never disconnects them.
#[derive(Default)]
struct McpConfigWatch {
    loaded: bool,
    project_mtime: Option<SystemTime>,
    global_mtime: Option<SystemTime>,
    /// Servers currently connected by this poller (name → connected config).
    managed: HashMap<String, McpServerConfig>,
    /// Connecting queue: servers whose last connect failed, retried one at a
    /// time on each pass of the poll loop until they connect (moved to
    /// `managed`) or their config is removed/changed/disabled (dropped).
    pending: HashMap<String, McpServerConfig>,
}

fn file_mtime(path: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// Format a token count as a compact human-readable string.
///
/// Below 1,000 the raw number is returned; 1,000+ is scaled to `K` and
/// 1,000,000+ to `M`, each with one decimal place (trailing `.0` trimmed).
/// e.g. `512` → `"512"`, `1_200` → `"1.2K"`, `128_000` → `"128K"`,
/// `1_500_000` → `"1.5M"`.
pub(crate) fn format_token_count(n: u64) -> String {
    fn scale(n: u64, unit: u64, suffix: &str) -> String {
        let whole = n / unit;
        let tenths = (n % unit) * 10 / unit;
        if tenths == 0 { format!("{whole}{suffix}") } else { format!("{whole}.{tenths}{suffix}") }
    }
    if n >= 1_000_000 {
        scale(n, 1_000_000, "M")
    } else if n >= 1_000 {
        scale(n, 1_000, "K")
    } else {
        n.to_string()
    }
}

/// Reconcile connected MCP servers against the on-disk config.
///
/// Connects newly-added or changed enabled servers, and disconnects servers
/// that were removed, disabled, or changed. Only servers previously connected
/// by this function (tracked in `watch.managed`) are eligible for
/// disconnection — ACP-session servers are left untouched. An mtime early-out
/// skips the config reload when neither file has changed; retrying the
/// connecting queue is the caller's job (see `start_mcp_config_polling`'s
/// loop and [`retry_pending_mcp_servers`]).
async fn reconcile_mcp_config(
    manager: &Arc<dyn McpClientProvider + Send + Sync>,
    watch: &mut McpConfigWatch,
) {
    let project_path = McpServersConfig::project_config_path().ok();
    let global_path = McpServersConfig::global_config_path();
    let project_mtime = project_path.as_deref().and_then(file_mtime);
    let global_mtime = file_mtime(&global_path);

    if watch.loaded && watch.project_mtime == project_mtime && watch.global_mtime == global_mtime {
        return;
    }

    let desired = match McpServersConfig::load_all() {
        Ok(servers) => servers,
        Err(e) => {
            warn!("Failed to load MCP config for reconcile: {}", e);
            return;
        }
    };

    apply_mcp_reconcile(manager, watch, desired.into_iter().map(|e| e.config).collect()).await;

    watch.loaded = true;
    watch.project_mtime = project_mtime;
    watch.global_mtime = global_mtime;
}

/// Connect one MCP server via the transport its config names, abandoning
/// the attempt after [`MCP_CONNECT_TIMEOUT`] — a hung server must not stall
/// the connecting queue's sequential pass for the other queued servers.
async fn connect_mcp_server(
    manager: &Arc<dyn McpClientProvider + Send + Sync>,
    config: &McpServerConfig,
) -> Result<(), drift_tools::McpError> {
    let name = config.name.clone();
    let connect = match config.transport {
        McpTransport::Http => {
            let url = config.url.clone().unwrap_or_default();
            manager.connect_http(name.clone(), url, config.auth_header.clone())
        }
        McpTransport::Stdio => {
            manager.connect_stdio(name.clone(), config.command.clone(), config.args.clone())
        }
    };
    match tokio::time::timeout(MCP_CONNECT_TIMEOUT, connect).await {
        Ok(result) => result,
        Err(_) => Err(drift_tools::McpError::ClientError(format!(
            "connect to '{name}' timed out after {}s",
            MCP_CONNECT_TIMEOUT.as_secs()
        ))),
    }
}

/// Apply a desired set of MCP server configs against the currently-managed
/// set, connecting new/changed servers and disconnecting removed/disabled/
/// changed ones. Pure of filesystem IO so it can be tested directly.
///
/// A server whose connect fails is pushed onto the connecting queue
/// (`watch.pending`) and retried every tick by [`retry_pending_mcp_servers`];
/// it leaves the queue when a retry succeeds (moved to `watch.managed`) or
/// when a later config removes, disables, or changes it.
async fn apply_mcp_reconcile(
    manager: &Arc<dyn McpClientProvider + Send + Sync>,
    watch: &mut McpConfigWatch,
    desired_configs: Vec<McpServerConfig>,
) {
    let mut desired_map: HashMap<String, McpServerConfig> = HashMap::new();
    for config in desired_configs {
        if config.enabled {
            desired_map.insert(config.name.clone(), config);
        }
    }

    let to_remove: Vec<String> = watch
        .managed
        .iter()
        .filter(|(name, prev)| desired_map.get(*name).map(|cur| cur != *prev).unwrap_or(true))
        .map(|(name, _)| name.clone())
        .collect();
    for name in &to_remove {
        match manager.disconnect(name.clone()).await {
            Ok(()) => info!("Disconnected MCP server '{}' (config change)", name),
            Err(drift_tools::McpError::ServerNotFound(_)) => {}
            Err(e) => warn!("Failed to disconnect MCP server '{}': {}", name, e),
        }
        watch.managed.remove(name);
    }

    // Purge queue entries whose config disappeared or changed: the connect
    // loop below re-queues them under the new config if still desired.
    watch
        .pending
        .retain(|name, prev| desired_map.get(name).map(|cur| cur == prev).unwrap_or(false));

    for (name, config) in &desired_map {
        if watch.managed.get(name) == Some(config) {
            continue;
        }
        match connect_mcp_server(manager, config).await {
            Ok(()) => {
                info!("Connected MCP server '{}' from config", name);
                watch.managed.insert(name.clone(), config.clone());
                watch.pending.remove(name);
            }
            Err(drift_tools::McpError::DuplicateServer(_)) => {
                // Connected outside this poller (e.g. by an ACP session):
                // track as managed, no retry needed.
                watch.managed.insert(name.clone(), config.clone());
                watch.pending.remove(name);
            }
            Err(e) => {
                warn!("Failed to connect MCP server '{}': {} (queued for retry)", name, e);
                watch.pending.insert(name.clone(), config.clone());
            }
        }
    }
}

/// Retry every server in the connecting queue (`watch.pending`): a
/// successful connect moves the entry to `watch.managed` (removing it from
/// the queue); a failure leaves it queued for the next tick. No-op when the
/// queue is empty, so a steady state costs nothing per tick.
async fn retry_pending_mcp_servers(
    manager: &Arc<dyn McpClientProvider + Send + Sync>,
    watch: &mut McpConfigWatch,
) {
    if watch.pending.is_empty() {
        return;
    }
    let queued: Vec<McpServerConfig> = watch.pending.values().cloned().collect();
    for config in queued {
        match connect_mcp_server(manager, &config).await {
            Ok(()) => {
                info!("Connected MCP server '{}' from config (retry)", config.name);
                watch.managed.insert(config.name.clone(), config.clone());
                watch.pending.remove(&config.name);
            }
            Err(drift_tools::McpError::DuplicateServer(_)) => {
                watch.managed.insert(config.name.clone(), config.clone());
                watch.pending.remove(&config.name);
            }
            Err(_) => {}
        }
    }
}

/// ACP Server for the Drift AI agent framework.
pub struct AcpServer {
    /// Shared server state.
    state: ServerState,
}

/// Inputs that turn the tool-execution path into ask-mode: the gap
/// classification base, the interactive prompter, and the session overlay.
pub(crate) struct AskResolution<'a> {
    pub base: &'a PermissionSet,
    pub prompter: &'a dyn drift_tools::PermissionPrompter,
    pub overlay: crate::acp_permission::SessionOverlay,
    /// `true` under `PermissionMode::Plan`: a mutating permission is denied
    /// before ever reaching the overlay/base policy/prompter, and a
    /// non-mutating gap auto-allows without ever prompting. See
    /// [`drift_tools::resolve_permission_with_mode`].
    pub plan_mode: bool,
}

/// Policy for spilling oversized tool results to disk: a result whose
/// serialized content exceeds `max_inline_bytes` is written to a file under
/// `outputs_dir` and replaced in the conversation by a plain-text metadata
/// pointer (byte count + path + how to read it back with `file_read`/
/// `file_grep`), so one huge output can't blow up the context window.
#[derive(Debug, Clone)]
pub(crate) struct ToolResultSpill {
    /// Directory receiving spilled outputs; created on demand.
    outputs_dir: std::path::PathBuf,
    /// Serialized-content byte threshold above which a result spills.
    max_inline_bytes: usize,
}

/// Global sequence for spilled outputs of id-less tool calls, keeping file
/// names unique when several parallel calls lack provider-assigned ids.
static SPILL_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl ToolResultSpill {
    #[cfg(test)]
    pub(crate) fn for_test(outputs_dir: std::path::PathBuf, max_inline_bytes: usize) -> Self {
        Self { outputs_dir, max_inline_bytes }
    }

    /// Builds the spill policy for a session: `<session_dir>/outputs/` when
    /// persistence is enabled. With `--no-session-persistence` there is no
    /// on-disk session directory, so outputs spill to a per-session directory
    /// under the system temp dir instead of disabling the feature — an
    /// oversized result would otherwise still blow up the context window.
    async fn for_session(state: &ServerState, session_id: &DriftSessionId) -> Self {
        let outputs_dir =
            state.session_manager.session_outputs_dir(session_id).await.unwrap_or_else(|| {
                std::env::temp_dir().join("drift").join("outputs").join(&session_id.0)
            });
        Self { outputs_dir, max_inline_bytes: state.tool_result_max_inline_bytes }
    }

    /// Spills `result`'s content to disk when it exceeds the byte budget,
    /// returning the (possibly rewritten) result. Write failures degrade to
    /// keeping the original content inline: losing the output is worse than
    /// an oversized message.
    ///
    /// A top-level `media` array (the convention `media_read` and any other
    /// vision-capable tool use — see `Self::extract_tool_media`) is excluded
    /// from both the size check and the spilled file: it's about to be
    /// lifted onto `ToolResultInfo::media` and sent as a native image
    /// content block, not read back as JSON text, so counting its base64
    /// bulk against the inline budget would spill (and destroy) the image
    /// on every real photo — undermining the whole point of attaching one.
    pub(crate) fn apply(&self, result: ToolResult) -> ToolResult {
        let (measured, media) = match &result.content {
            serde_json::Value::Object(obj) if obj.contains_key("media") => {
                let mut rest = obj.clone();
                let media = rest.remove("media");
                (serde_json::Value::Object(rest), media)
            }
            other => (other.clone(), None),
        };

        let serialized = match serde_json::to_string(&measured) {
            Ok(s) => s,
            Err(_) => return result,
        };
        let byte_count = serialized.len();
        if byte_count <= self.max_inline_bytes {
            return result;
        }
        let file_name = match &result.id {
            Some(id) => format!("call_{}.log", sanitize_file_component(id)),
            None => format!(
                "call_seq_{}.log",
                SPILL_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ),
        };
        let path = self.outputs_dir.join(file_name);
        let body = match &measured {
            serde_json::Value::String(s) => s.clone(),
            other => serde_json::to_string_pretty(other).unwrap_or(serialized),
        };
        if let Err(e) =
            std::fs::create_dir_all(&self.outputs_dir).and_then(|()| std::fs::write(&path, &body))
        {
            tracing::warn!(
                "failed to spill oversized tool result ({} bytes) to {:?}: {}; keeping it inline",
                byte_count,
                path,
                e
            );
            return result;
        }

        // A result whose shape is known (command output, search hits) keeps
        // its informative parts inline -- head and tail of a log, the first
        // matches per file -- and is spilled only if still too big trimmed.
        let mut trimmed = measured.clone();
        if let Some(cut) =
            crate::result_trim::trim(&result.name, &mut trimmed, self.max_inline_bytes)
            && serde_json::to_string(&trimmed)
                .map(|s| s.len() <= self.max_inline_bytes)
                .unwrap_or(false)
        {
            let note = format!(
                "[Output trimmed: {cut}. Full {} bytes saved to {}; read it with file_read \
                 (start_line/end_line) or search it with file_search.]",
                format_with_thousands_separators(byte_count),
                path.display()
            );
            let content = match (trimmed, media) {
                (serde_json::Value::Object(mut obj), media) => {
                    obj.insert("note".into(), serde_json::Value::String(note));
                    if let Some(media) = media {
                        obj.insert("media".into(), media);
                    }
                    serde_json::Value::Object(obj)
                }
                (other, _) => other,
            };
            return ToolResult { content, ..result };
        }

        let pointer = format!(
            "[Tool output too large: {} bytes — saved to {}]\n\
             Read a line range of it with file_read (start_line/end_line) or search it with \
             file_search to inspect specific parts.",
            format_with_thousands_separators(byte_count),
            path.display()
        );
        // The pointer replaces only the measured (non-media) text; a
        // `media` array, if present, survives untouched so the image is
        // still delivered.
        let content = match media {
            Some(media) => {
                serde_json::json!({ "note": pointer, "media": media })
            }
            None => serde_json::Value::String(pointer),
        };
        ToolResult { content, ..result }
    }
}

/// Makes a tool-call id safe to use as a file-name component.
fn sanitize_file_component(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect()
}

/// Renders a byte count with `,` thousands separators (e.g. `421,337`).
fn format_with_thousands_separators(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Validated arguments for a `schedule_wakeup` tool call.
///
/// Exactly one of two ways to say "when": a relative `delay_seconds`, or an
/// absolute `wakeup_at` timestamp. Both normalize to `delay_seconds` for the
/// *next* sleep (computed fresh each time from "now"), so the sleep/spawn
/// code only ever deals with a duration. `interval` additionally carries the
/// original spec, needed only to reschedule a recurring `wakeup_at` wakeup:
/// each firing computes the next absolute target as `fired_at + interval`
/// rather than re-adding the original `delay_seconds` to a *new* "now" (which
/// would drift the schedule later by however long the turn itself took to
/// run).
#[derive(Debug, Clone)]
struct ScheduledWakeup {
    delay_seconds: f64,
    reason: String,
    prompt: String,
    recurring: bool,
    interval: WakeupInterval,
    /// For a recurring wakeup registered in [`ActiveWakeupRegistry`]: the
    /// live union of prompts merged into this chain. Each firing reads the
    /// current contents (joined with blank lines), so a later merge takes
    /// effect on the very next firing. `None` for one-shot wakeups and in
    /// tests -- `prompt` is used directly.
    shared_prompts: Option<Arc<std::sync::RwLock<Vec<String>>>>,
}

impl ScheduledWakeup {
    /// The prompt text for the next firing: the merged union when this is a
    /// deduplicated recurring chain, else the original single prompt.
    fn effective_prompt(&self) -> String {
        match &self.shared_prompts {
            Some(cell) => {
                let prompts = cell.read().unwrap_or_else(|p| p.into_inner());
                if prompts.is_empty() { self.prompt.clone() } else { prompts.join("\n\n") }
            }
            None => self.prompt.clone(),
        }
    }
}

/// How a recurring `ScheduledWakeup` computes its *next* firing once the
/// current one fires. Irrelevant for one-shot wakeups.
#[derive(Debug, Clone, Copy)]
enum WakeupInterval {
    /// `delay_seconds` was given directly: reschedule with the same delay
    /// from whenever the wakeup actually fires (existing behavior).
    Delay,
    /// `wakeup_at` was given: reschedule at `fired_at + duration`, where
    /// `duration` is the gap between the original `wakeup_at` and the moment
    /// `schedule_wakeup` was called — so a "wake me every 15 minutes"
    /// absolute-timestamp wakeup keeps a stable 15-minute cadence instead of
    /// drifting later by each turn's own run time.
    FixedInterval(chrono::Duration),
}

impl ScheduledWakeup {
    /// Returns the request to use for the *next* firing of a recurring
    /// wakeup, called right before rescheduling (i.e. "now" is the actual
    /// fire time, not the original call time). `Delay` wakeups repeat
    /// unchanged; `FixedInterval` wakeups get a freshly computed
    /// `delay_seconds` so the cadence between *targets* stays stable rather
    /// than drifting later by however long each turn took to run.
    fn rescheduled(&self) -> ScheduledWakeup {
        match self.interval {
            WakeupInterval::Delay => self.clone(),
            WakeupInterval::FixedInterval(interval) => {
                let delay_seconds = interval.num_milliseconds() as f64 / 1000.0;
                ScheduledWakeup { delay_seconds, ..self.clone() }
            }
        }
    }
}

/// `/task`-visible registration for one `schedule_wakeup` background task.
///
/// Carried through every recurrence of a recurring wakeup: the whole chain
/// shows up as a single `Running` entry in `/task`, and `/task cancel <id>`
/// trips `cancel_token`, which both interrupts the current sleep/turn and
/// stops the chain from rescheduling itself.
#[derive(Debug, Clone)]
struct WakeupTaskRegistration {
    task_id: String,
    progress: drift_core::background_task::ProgressHandle,
    cancel_token: tokio_util::sync::CancellationToken,
}

/// One live recurring wakeup chain, tracked so a repeated
/// `schedule_wakeup(recurring)` call for the same session with the same
/// interval merges into the existing chain instead of spawning a parallel
/// duplicate. A model driving an autonomous loop tends to re-call
/// `schedule_wakeup` every turn; without dedup each call stacks another
/// infinite chain, multiplying wakeups.
///
/// `prompts` is shared with the running chain: each firing reads the
/// current union of prompts (joined when several were merged), so a merge
/// takes effect on the very next firing without restarting the chain.
#[derive(Clone)]
pub(crate) struct ActiveRecurringWakeup {
    task_id: String,
    delay_seconds: f64,
    prompts: Arc<std::sync::RwLock<Vec<String>>>,
    cancel_token: tokio_util::sync::CancellationToken,
}

/// Registry of live recurring wakeup chains, keyed by session id.
pub(crate) type ActiveWakeupRegistry = Arc<Mutex<HashMap<String, Vec<ActiveRecurringWakeup>>>>;

/// Two recurring intervals are "the same" for dedup purposes when they
/// differ by under a second: `delay_seconds` derived from `wakeup_at` is
/// fractional, and a model re-issuing "every 15 minutes" a moment later
/// computes a target milliseconds off the original.
fn same_wakeup_interval(a: f64, b: f64) -> bool {
    (a - b).abs() < 1.0
}

/// Derives the last-4-characters suffix of an API key for display (e.g.
/// `/metadata`'s `_meta.apiKeySuffix`), without ever exposing the rest of
/// the key. Returns `None` for a missing key, an empty key, or a key with
/// fewer than 4 characters (masking a 1-3 character "key" as its own last
/// few characters wouldn't actually hide anything -- there'd be nothing
/// left to hide). Byte-based, not `str`-index-based, so a key containing
/// multi-byte characters can never panic on a non-UTF-8-boundary slice.
pub(crate) fn mask_api_key_suffix(api_key: Option<&str>) -> Option<String> {
    let key = api_key?;
    let bytes = key.as_bytes();
    if bytes.len() < 4 {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes[bytes.len() - 4..]).into_owned())
}

impl AcpServer {
    /// Creates a new AcpServer with the given configuration.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        provider_config: DriftProviderConfig,
        tool_registry: ToolRegistry,
        mcp_client_manager: McpClientManager,
        session_manager: SessionManager,
        workflow_definition: Option<WorkflowDefinition>,
        preload_session_id: Option<String>,
        stream: bool,
        compaction: CompactionConfig,
        permissions: PermissionRuntime,
        system_prompt: String,
        turn_timeout: Option<Duration>,
        memory: MemoryBinding,
        tool_result_max_inline_bytes: usize,
        hooks: drift_tools::hooks_config::HooksConfig,
        default_tool_timeout: Duration,
        config: Arc<crate::config::DriftConfig>,
    ) -> AcpServerResult<Self> {
        let context_window = provider_config.context_window.unwrap_or(0) as u64;
        let model = provider_config.model.clone();
        let api_key_suffix = mask_api_key_suffix(provider_config.api_key.as_deref());
        let requires_reasoning_content_field =
            provider_config.effective_requires_reasoning_content();
        let max_generations_per_turn = provider_config.effective_max_generations_per_turn();
        let startup_config = Arc::new(provider_config.clone());
        let provider = DriftProvider::new(provider_config)?;
        let acp_binding = AcpBinding::with_shared(Arc::new(session_manager.clone()));

        let state = ServerState {
            // Hot-swappable wrapper: ACP `_cc.leafai/provider/set` replaces the inner
            // provider at runtime via `TextGenerator::swap` (see
            // `provider_set.rs`); in-flight turns keep their own handle.
            provider: Arc::new(Mutex::new(drift_provider::HotSwapProvider::new(Arc::new(
                Mutex::new(provider),
            )))) as Arc<Mutex<dyn TextGenerator>>,
            tool_registry: Arc::new(tool_registry),
            mcp_client_manager: Arc::new(mcp_client_manager),
            session_manager,
            acp_binding,
            workflow_definition,
            preload_session_id,
            stream,
            compaction,
            context_window,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout,
            model: Arc::new(tokio::sync::RwLock::new(model)),
            api_key_suffix: Arc::new(tokio::sync::RwLock::new(api_key_suffix)),
            permissions,
            system_prompt,
            memory,
            tool_result_max_inline_bytes,
            hooks,
            requires_reasoning_content_field,
            max_generations_per_turn,
            provider_config: Some(startup_config),
            default_tool_timeout,
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            resolved_path: config.resolve_path(),
            config,
        };

        state.connections.approvals().set_grace(state.config.approval_grace());
        state.tool_registry.changes().set_enabled(state.config.emits_file_diffs());

        Ok(Self { state })
    }

    /// Consumes the server, returning its inner state. Lets chat mode reuse
    /// `AcpServer::new`'s setup (provider/tool-registry construction, error
    /// handling) without going through ACP's stdio transport.
    #[cfg(feature = "chat")]
    pub(crate) fn into_state(self) -> ServerState {
        self.state
    }

    /// Pre-restore a session from disk if `preload_session_id` is set.
    ///
    /// If the session exists on disk, it is loaded into memory. If it does
    /// **not** exist on disk, drift does **not** create a fresh one here — the
    /// client must explicitly create one via `session/new`. This keeps the
    /// `--session <id>` flag strictly a "resume" operation: a typo or wrong
    /// `--cwd` won't silently start a brand-new session under the requested ID.
    pub async fn pre_restore_session(state: &ServerState) {
        if let Some(ref sid) = state.preload_session_id {
            info!("Pre-restoring session: {}", sid);
            let session_id = DriftSessionId(sid.clone());
            if !state.session_manager.session_exists(&session_id).await {
                let restored = state.session_manager.restore_session(&session_id).await;
                if restored.is_none() {
                    tracing::warn!(
                        "Session {} not found on disk under the current project directory \
                         (cwd). Re-run with the correct `--cwd` matching the session's \
                         original working directory, or omit `--session` to start fresh.",
                        sid
                    );
                }
            }
        }
    }

    /// Runs the ACP server with stdio transport.
    ///
    /// Takes `&self` (not `self`) so a caller can run this concurrently with
    /// [`Self::run_ws`] against the same server — e.g. `tokio::try_join!` —
    /// both share `self.state` and therefore the same sessions,
    /// `ConnectionRegistry`, etc., exactly like two separate stdio processes
    /// pointed at the same `--session <id>` today.
    pub async fn run(&self) -> AcpServerResult<()> {
        info!("Starting Drift ACP server...");

        let state = self.state.clone();

        Self::pre_restore_session(&state).await;

        // One epoch for the process's single stdio connection; never cleaned
        // up (see [`ConnectionRegistry`]'s doc comment) since the process
        // exits when this connection ends.
        let epoch: ConnectionEpoch = Arc::new(ConnectionMeta::default());

        Self::agent_component(state, epoch)
            // Use tokio's blocking stdout/stdin rather than ACP's Stdio (which
            // wraps stdout in `blocking::Unblock` → O_NONBLOCK). When the pipe
            // buffer fills because the peer isn't reading fast enough, a
            // non-blocking write fails with EAGAIN (os error 35), which
            // propagates through the transport task and kills the JSON-RPC
            // server.  tokio's stdout handles backpressure by blocking in
            // `spawn_blocking` instead — the process stays alive and recovers
            // once the peer catches up.
            .connect_to(ByteStreams::new(
                tokio::io::stdout().compat_write(),
                tokio::io::stdin().compat(),
            ))
            .await
            .map_err(AcpServerError::ProtocolError)?;

        info!("Drift ACP server shutdown complete.");
        Ok(())
    }

    /// Builds the fully wired ACP agent component (all request/notification/
    /// dispatch handlers registered) without binding it to a transport.
    ///
    /// Shared by the stdio transport ([`run`](Self::run)) and the WebSocket
    /// transport ([`run_ws`](Self::run_ws) in `acp_ws`): each transport
    /// connects the returned component to its own byte/line streams.
    ///
    /// `epoch` identifies this specific connection in [`ConnectionRegistry`]
    /// entries it inserts, so a WebSocket connection's entries can later be
    /// distinguished from a different connection's for the same session id
    /// (see [`Self::remove_connections_for_epoch`]).
    pub(crate) fn agent_component(
        state: ServerState,
        epoch: ConnectionEpoch,
    ) -> impl ConnectTo<Client> + 'static {
        let state_init = state.clone();
        let state_session = state.clone();
        let epoch_session = epoch.clone();
        let epoch_init = epoch.clone();
        let epoch_close = epoch.clone();
        let epoch_delete = epoch.clone();
        let epoch_mode = epoch.clone();
        let epoch_config = epoch.clone();
        let epoch_cancel = epoch.clone();
        let state_load = state.clone();
        let state_resume = state.clone();
        let state_close = state.clone();
        let state_list = state.clone();
        let state_delete = state.clone();
        let state_mode = state.clone();
        let state_config = state.clone();
        let state_auth = state.clone();
        let state_prompt = state.clone();
        let state_cancel = state.clone();
        let state_dispatch = state.clone();
        let epoch_prompt = epoch.clone();
        let epoch_load = epoch.clone();
        let epoch_resume = epoch.clone();
        let epoch_dispatch = epoch.clone();
        let epoch_list = epoch.clone();
        // One per connection. The handlers below run in the dispatch loop, which reads the
        // next frame only when they return: anything that may wait goes in a lane.
        let lanes = SessionLanes::new(epoch.revoked.clone());
        let lanes_new = lanes.clone();
        let lanes_load = lanes.clone();
        let lanes_resume = lanes.clone();
        let lanes_close = lanes.clone();
        let lanes_list = lanes.clone();
        let lanes_delete = lanes.clone();
        let lanes_mode = lanes.clone();
        let lanes_config = lanes.clone();
        let lanes_prompt = lanes.clone();
        let lanes_dispatch = lanes.clone();

        Agent
            .builder()
            .name("drift-agent")
            .on_receive_request(
                move |initialize: InitializeRequest, responder, _connection| {
                    let state = state_init.clone();
                    let epoch = epoch_init.clone();
                    async move {
                        if initialize
                            .meta
                            .as_ref()
                            .and_then(|m| m.get("cc.leafai/peerClient"))
                            .and_then(serde_json::Value::as_bool)
                            == Some(true)
                        {
                            state.connections.enter_peer_mode(&epoch).await;
                        }
                        let checkpoints = initialize
                            .meta
                            .as_ref()
                            .and_then(|m| {
                                m.get(crate::session_history::HISTORY_CHECKPOINTS_META_KEY)
                            })
                            .and_then(serde_json::Value::as_bool)
                            == Some(true);
                        epoch.checkpoints.store(checkpoints, Ordering::SeqCst);
                        Self::handle_initialize(state, initialize, responder).await;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |new_session: NewSessionRequest,
                      responder,
                      connection: ConnectionTo<Client>| {
                    let state = state_session.clone();
                    let epoch = epoch_session.clone();
                    lanes_new.run(
                        NEW_SESSION_LANE,
                        Self::handle_new_session(state, new_session, responder, connection, epoch),
                    );
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |load_session: LoadSessionRequest,
                      responder,
                      connection: ConnectionTo<Client>| {
                    let state = state_load.clone();
                    let epoch = epoch_load.clone();
                    // Restoring and replaying a long session takes long enough that, done
                    // here, it held up every other request on the connection: a client
                    // opening several sessions got them strictly one after another. The
                    // place in line is taken here, in arrival order; the work runs beside
                    // the dispatch loop.
                    let mut turn = lanes_load.enter(load_session.session_id.0.as_ref());
                    async move {
                        let spawn_conn = connection.clone();
                        let task = async move {
                            turn.reached().await;
                            Self::handle_load_session(
                                state,
                                load_session,
                                responder,
                                spawn_conn,
                                epoch,
                            )
                            .await;
                            drop(turn);
                            Ok::<(), AcpError>(())
                        };
                        if let Err(e) = connection.spawn(task) {
                            error!("Failed to spawn session/load handler: {e}");
                        }
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |resume_session: ResumeSessionRequest,
                      responder,
                      connection: ConnectionTo<Client>| {
                    let state = state_resume.clone();
                    let epoch = epoch_resume.clone();
                    let session = resume_session.session_id.0.to_string();
                    lanes_resume.run(
                        &session,
                        Self::handle_resume_session(
                            state,
                            resume_session,
                            responder,
                            connection,
                            epoch,
                        ),
                    );
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |close_session: CloseSessionRequest,
                      responder: agent_client_protocol::Responder<CloseSessionResponse>,
                      _connection| {
                    let state = state_close.clone();
                    let epoch = epoch_close.clone();
                    let session = close_session.session_id.0.to_string();
                    lanes_close.run(&session.clone(), async move {
                        if !state.connections.permits(&session, &epoch) {
                            let _ = responder.respond_with_error(AcpError::new(
                                -32602,
                                "session not found or not accessible",
                            ));
                            return;
                        }
                        Self::handle_close_session(state, close_session, responder, epoch).await;
                    });
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |list_sessions: ListSessionsRequest, responder, _connection| {
                    let state = state_list.clone();
                    let epoch = epoch_list.clone();
                    lanes_list.run(
                        LIST_LANE,
                        Self::handle_list_sessions(state, list_sessions, responder, epoch),
                    );
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |delete_session: DeleteSessionRequest,
                      responder: agent_client_protocol::Responder<DeleteSessionResponse>,
                      _connection| {
                    let state = state_delete.clone();
                    let epoch = epoch_delete.clone();
                    let session = delete_session.session_id.0.to_string();
                    lanes_delete.run(&session.clone(), async move {
                        if !state.connections.permits(&session, &epoch) {
                            let _ = responder.respond_with_error(AcpError::new(
                                -32602,
                                "session not found or not accessible",
                            ));
                            return;
                        }
                        Self::handle_delete_session(state, delete_session, responder).await;
                    });
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |set_mode: SetSessionModeRequest,
                      responder: agent_client_protocol::Responder<SetSessionModeResponse>,
                      _connection| {
                    let state = state_mode.clone();
                    let epoch = epoch_mode.clone();
                    let session = set_mode.session_id.0.to_string();
                    lanes_mode.run(&session.clone(), async move {
                        if !state.connections.permits(&session, &epoch) {
                            let _ = responder.respond_with_error(AcpError::new(
                                -32602,
                                "session not found or not accessible",
                            ));
                            return;
                        }
                        Self::handle_set_session_mode(state, set_mode, responder).await;
                    });
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |set_config: SetSessionConfigOptionRequest,
                      responder: agent_client_protocol::Responder<
                    SetSessionConfigOptionResponse,
                >,
                      _connection| {
                    let state = state_config.clone();
                    let epoch = epoch_config.clone();
                    let session = set_config.session_id.0.to_string();
                    lanes_config.run(&session.clone(), async move {
                        if !state.connections.permits(&session, &epoch) {
                            let _ = responder.respond_with_error(AcpError::new(
                                -32602,
                                "session not found or not accessible",
                            ));
                            return;
                        }
                        Self::handle_set_config_option(state, set_config, responder).await;
                    });
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |authenticate: AuthenticateRequest, responder, _connection| {
                    let state = state_auth.clone();
                    async move {
                        Self::handle_authenticate(state, authenticate, responder).await;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |prompt: PromptRequest,
                      responder: agent_client_protocol::Responder<PromptResponse>,
                      connection: ConnectionTo<Client>| {
                    let state = state_prompt.clone();
                    let epoch = epoch_prompt.clone();
                    let lanes = lanes_prompt.clone();
                    async move {
                        // Before any later frame is looked at: it narrows what they may do.
                        if crate::agent_conn::depth_from_meta(prompt.meta.as_ref()) > 0 {
                            state.connections.enter_peer_mode(&epoch).await;
                        }
                        // The lane holds the prompt behind earlier requests for its session (its
                        // output must not land in the middle of a `session/load`'s replay) and
                        // admits successive prompts in arrival order. It is left as soon as the
                        // prompt is queued: later requests do not wait for the turn.
                        let session = prompt.session_id.0.to_string();
                        lanes.run(&session, async move {
                            let ticket = match Self::admit_prompt(&state, &prompt, &epoch).await {
                                Ok(ticket) => ticket,
                                Err(error) => {
                                    let _ = responder.respond_with_error(error);
                                    return;
                                }
                            };
                            if let Some(ticket) = ticket.as_ref() {
                                let id = Some(ticket.id());
                                Self::queue_progress(&connection, &prompt, "queued", id);
                            }
                            Self::spawn_prompt(state, prompt, responder, connection, epoch, ticket);
                        });
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_notification(
                move |cancel: CancelNotification, _connection| {
                    let state = state_cancel.clone();
                    let epoch = epoch_cancel.clone();
                    async move {
                        if !state.connections.permits(cancel.session_id.0.as_ref(), &epoch) {
                            return Ok(());
                        }
                        Self::handle_cancel(state, cancel).await;
                        Ok(())
                    }
                },
                on_receive_notification!(),
            )
            .on_receive_dispatch(
                move |message: Dispatch, cx: ConnectionTo<Client>| {
                    let state = state_dispatch.clone();
                    let epoch = epoch_dispatch.clone();
                    let lanes = lanes_dispatch.clone();
                    async move {
                        let (method, session) = match &message {
                            // Responses to requests *we* initiated (e.g.
                            // `session/request_permission`) must be forwarded to
                            // the awaiting task; dropping the router cancels its
                            // oneshot and the request fails with "never received".
                            Dispatch::Response(..) => {
                                let Dispatch::Response(result, router) = message else {
                                    return Ok(());
                                };
                                return router.route_with_result(result);
                            }
                            // Fire-and-forget: erroring on unhandled notifications breaks
                            // session resume where clients may replay cached dispatches
                            // the server no longer cares about.
                            Dispatch::Notification(_) => return Ok(()),
                            Dispatch::Request(request, _) => (
                                request.method().to_string(),
                                request
                                    .params()
                                    .get("sessionId")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string),
                            ),
                        };
                        // Immediate, and about a prompt that is already queued: neither waits
                        // for anything, so neither has to wait its turn.
                        if method == SESSION_PROMOTE_METHOD {
                            Self::handle_promote(&state, message, &epoch);
                            return Ok(());
                        }
                        if method == SESSION_DEQUEUE_METHOD {
                            Self::handle_dequeue(&state, message, &epoch);
                            return Ok(());
                        }
                        // Before any later frame is looked at: it narrows what they may do.
                        if method == SESSION_ENQUEUE_METHOD {
                            state.connections.enter_peer_mode(&epoch).await;
                        }
                        lanes.run(session.as_deref().unwrap_or(OTHER_LANE), async move {
                            Self::handle_extension(state, message, cx, epoch).await;
                        });
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_dispatch!(),
            )
            // The peer has stopped sending: answer what it had sent before the connection ends
            // (over stdio the process ends with it).
            .on_close(move |_connection| async move {
                lanes.idle().await;
                Ok(())
            })
    }

    /// Runs an admitted prompt's turn beside everything else on the connection.
    fn spawn_prompt(
        state: ServerState,
        prompt: PromptRequest,
        responder: agent_client_protocol::Responder<PromptResponse>,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
        ticket: Option<crate::prompt_queue::Ticket>,
    ) {
        // Web clients opt in per prompt. Peers, management commands and
        // ordinary ACP clients retain connection-scoped cancellation.
        let keep_running = ticket.is_some()
            && !epoch.is_peer()
            && epoch.revoked.is_some()
            && prompt
                .meta
                .as_ref()
                .and_then(|m| m.get("cc.leafai/keepRunning"))
                .and_then(serde_json::Value::as_bool)
                == Some(true);
        let expiry = epoch.revoked.clone().filter(|_| keep_running && epoch.owner().is_some());
        let turn_conn = connection.clone();
        let task = async move {
            use futures::FutureExt;
            let handled = std::panic::AssertUnwindSafe(Self::handle_prompt_request(
                state, prompt, responder, turn_conn, epoch, ticket, expiry,
            ))
            .catch_unwind()
            .await;
            if let Err(payload) = handled {
                error!("prompt handler panicked: {}", panic_message(payload.as_ref()));
            }
            Ok::<(), AcpError>(())
        };
        if keep_running {
            tokio::spawn(task);
        } else if let Err(e) = connection.spawn(task) {
            error!("Failed to spawn prompt handler: {e}");
        }
    }

    /// Handles an extension request (`_cc.leafai/...`): each group of methods
    /// has a module, and `provider_set` answers what the others do not claim, if only to say
    /// that there is no such method.
    async fn handle_extension(
        state: ServerState,
        other: Dispatch,
        cx: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
    ) {
        if let Dispatch::Request(ref req, _) = other {
            let m = req.method();
            if m == SESSION_ATTACH_METHOD || m == SESSION_DETACH_METHOD {
                Self::handle_session_attachment(&state, other, cx, epoch).await;
                return;
            }
            if m == SESSION_ENQUEUE_METHOD {
                Self::handle_enqueue(&state, other, cx, epoch).await;
                return;
            }
            if epoch.is_peer() {
                if let Dispatch::Request(_, responder) = other {
                    let _ = responder.respond_with_result(Err(AcpError::new(
                        -32601,
                        "extension not available to peer clients",
                    )));
                }
                return;
            }
            if m == crate::session_history::SESSION_HISTORY_METHOD {
                Self::handle_session_history(&state, other, &epoch).await;
                return;
            }
            if crate::projects::is_project_method(m) {
                crate::projects::handle_dispatch(&state, other, &epoch).await;
                return;
            }
            #[cfg(feature = "web")]
            if crate::web_workspace::is_workspace_store_method(m) {
                crate::web_workspace::handle_dispatch(&state, other, &epoch).await;
                return;
            }
            if crate::workspace_files::is_workspace_method(m) {
                crate::workspace_files::handle_dispatch(&state, other, epoch.owner()).await;
                return;
            }
        }
        crate::provider_set::handle_dispatch(&state, other).await;
    }

    /// Removes every [`ConnectionRegistry`] entry tagged with `epoch`. Thin
    /// wrapper over [`ConnectionRegistry::remove_epoch`] kept as an
    /// `AcpServer` method since `acp_ws` calls it alongside other
    /// `AcpServer::` functions.
    pub(crate) async fn remove_connections_for_epoch(state: &ServerState, epoch: &ConnectionEpoch) {
        state.connections.remove_epoch(epoch).await;
    }

    /// Runs the ACP server with the WebSocket transport, listening on `addr`.
    ///
    /// Takes `&self` (not `self`) for the same reason as [`Self::run`]: it
    /// lets a caller run this concurrently with the stdio transport against
    /// the same server, sharing `self.state`.
    ///
    /// See the `acp_ws` module for the transport implementation.
    pub(crate) async fn run_ws(
        &self,
        mut options: crate::acp_ws::ServeOptions,
    ) -> AcpServerResult<()> {
        info!("Starting Drift ACP server (WebSocket transport on {})...", options.addr);

        let state = self.state.clone();
        Self::pre_restore_session(&state).await;

        // `DRIFT_WS_FAST_KEEPALIVE` is an internal, undocumented escape
        // hatch used only by `acp_ws_e2e.rs` to exercise the real
        // idle-timeout-closes-the-connection behavior in milliseconds
        // instead of the production 30s/90s ping/idle-timeout schedule --
        // never set this in a real deployment.
        if std::env::var_os("DRIFT_WS_FAST_KEEPALIVE").is_some() {
            options.keepalive = crate::acp_ws::KeepaliveConfig::for_testing();
        }
        crate::acp_ws::serve(
            options,
            std::sync::Arc::new(crate::agent_link::InProcessLink::new(state)),
        )
        .await
    }

    /// Resolves which `_meta` map an `initialize` request's declared
    /// `clientTools` array should be parsed from (see
    /// [`drift_tools::parse_client_ext_tools`]).
    ///
    /// `clientCapabilities._meta` is checked FIRST -- that is where the
    /// reference `acp-go-sdk` actually places it
    /// (`InitializeRequest.ClientCapabilities.Meta`), confirmed against a
    /// real client (`agents/commands/acp.go`) sending exactly that shape --
    /// with a fallback to the request's own top-level `_meta` for any
    /// client that instead follows this crate's originally documented (but
    /// apparently never-exercised-by-a-real-client) convention. Both are
    /// the same `Meta = serde_json::Map<String, serde_json::Value>` type,
    /// so no conversion is needed either way.
    fn client_ext_tools_meta_source(
        req: &InitializeRequest,
    ) -> Option<&serde_json::Map<String, serde_json::Value>> {
        req.client_capabilities.meta.as_ref().or(req.meta.as_ref())
    }

    /// Handles initialize request.
    async fn handle_initialize(
        state: ServerState,
        req: InitializeRequest,
        responder: agent_client_protocol::Responder<InitializeResponse>,
    ) {
        info!("Received initialize request");

        // Capture the client's advertised capabilities and any declared
        // extension tools: together they decide which client-side tools
        // (canonical fs_*/terminal_* plus `_`-prefixed extension tools) are
        // surfaced to the model in `build_llm_tool_list`.
        *state.client_capabilities.write().await = Some(req.client_capabilities.clone());
        let ext_tools =
            drift_tools::parse_client_ext_tools(Self::client_ext_tools_meta_source(&req));
        if !ext_tools.is_empty() {
            info!(
                "Client declared {} extension tool(s): {}",
                ext_tools.len(),
                ext_tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>().join(", ")
            );
        }
        *state.client_ext_tools.write().await = ext_tools;
        let session_capabilities = SessionCapabilities::new()
            .list(SessionListCapabilities::new())
            .resume(SessionResumeCapabilities::new())
            .close(SessionCloseCapabilities::new())
            .delete(SessionDeleteCapabilities::new());

        // Surface the active model and available tool names to the client via
        // `_meta`. MCP tools connect per-session, so this reflects the tools
        // known at startup (built-in registry tools plus whatever MCP servers
        // are already connected).
        let tool_names = Self::initialize_meta_tool_names(&state).await;
        let mut meta = serde_json::Map::new();
        meta.insert(
            "model".to_string(),
            serde_json::Value::String(state.model.read().await.clone()),
        );
        meta.insert(
            "tools".to_string(),
            serde_json::Value::Array(
                tool_names.into_iter().map(serde_json::Value::String).collect(),
            ),
        );
        // Advertises drift-specific `session/set_config_option` config ids
        // this build recognizes -- currently just `system_prompt` (see
        // `Self::SYSTEM_PROMPT_CONFIG_ID`'s doc). Not a formal v1
        // `SessionConfigOption` list (that type's `SessionConfigKind` only
        // has `select`/`boolean` shapes, no freeform text, and the field
        // only exists on `NewSessionResponse`/`LoadSessionResponse`/
        // `ResumeSessionResponse` in this schema version anyway, not
        // `InitializeResponse`) -- surfaced here, once, via the same `_meta`
        // extensibility mechanism already used for `model`/`tools` above, so
        // a drift-aware client can discover it without per-session
        // boilerplate.
        meta.insert("configOptions".to_string(), Self::advertised_config_options_meta());

        let _ = responder.respond(
            InitializeResponse::new(req.protocol_version)
                .agent_capabilities(
                    AgentCapabilities::new()
                        .prompt_capabilities(agent_client_protocol::schema::v1::PromptCapabilities::new().image(true).embedded_context(true))
                        .load_session(true)
                        .session_capabilities(session_capabilities)
                        .meta(serde_json::Map::from_iter([(
                            SESSION_ATTACH_CAPABILITY.to_string(),
                            serde_json::json!({"version":1,"attach":SESSION_ATTACH_METHOD,"detach":SESSION_DETACH_METHOD,"sharing":"opt-in"}),
                        ),(
                            SESSION_QUEUE_CAPABILITY.to_string(),
                            serde_json::json!({"version":1,"enqueue":SESSION_ENQUEUE_METHOD,"discipline":"fifo","limit":64,"insert":"cc.leafai/insert","priorityReserve":1,"promote":SESSION_PROMOTE_METHOD,"dequeue":SESSION_DEQUEUE_METHOD,"progress":SESSION_QUEUE_PROGRESS}),
                        ),(
                            crate::session_history::SESSION_HISTORY_CAPABILITY.to_string(),
                            crate::session_history::capability(),
                        )])),
                )
                .meta(meta),
        );
    }

    /// Describes drift-specific `session/set_config_option` config ids for
    /// `_meta.configOptions` in `initialize`'s response. Each entry mirrors
    /// the shape of a v1 `SessionConfigOption` closely enough to be
    /// recognizable (`id`/`name`/`description`/`type`) without literally
    /// being one, since that type has no freeform-text variant.
    fn advertised_config_options_meta() -> serde_json::Value {
        serde_json::json!([{
            "id": Self::SYSTEM_PROMPT_CONFIG_ID,
            "name": "System prompt",
            "description": "Replaces this session's active system prompt. Set via \
                session/set_config_option with a plain string value (no 'type' field). \
                An empty or blank string reverts to the built-in default system prompt \
                (the same one a fresh session/new would inject), rather than clearing it \
                to an empty prompt.",
            "type": "string",
        }])
    }

    /// Builds the [`SessionModeState`] advertised for `session_id` in
    /// `session/new`, `session/load`, and `session/resume` responses:
    /// `current_mode_id` is the session's actually-effective permission mode
    /// (its `session/set_mode` override if one was installed, otherwise the
    /// server-wide configured default -- see
    /// [`crate::acp_permission::PermissionRuntime::effective_mode`]), and
    /// `available_modes` lists all five drift permission modes with their
    /// human-readable name/description, so a client can render a real mode
    /// picker and switch via the spec-standard `session/set_mode` -- which
    /// `handle_set_session_mode` actually honors, not just records as a
    /// label.
    ///
    /// `pub(crate)`: also used by [`crate::slash`]'s tests, which verify a
    /// `/mode` switch is reflected here exactly as a `session/set_mode`
    /// call would be (both write through the same
    /// `PermissionRuntime::set_mode_override`).
    pub(crate) async fn build_session_mode_state(
        state: &ServerState,
        session_id: &str,
    ) -> SessionModeState {
        let current = state.permissions.effective_mode(session_id).await;
        let available = crate::config::PermissionMode::ALL
            .iter()
            .map(|m| SessionMode::new(m.wire_id(), m.display_name()).description(m.description()))
            .collect();
        SessionModeState::new(current.wire_id(), available)
    }

    /// Builds a drift-specific `_meta` map describing `session_id`'s current
    /// state, for `LoadSessionResponse`/`ResumeSessionResponse`'s `_meta`
    /// field -- the same "advertise via the standard `_meta` extension
    /// point" convention already used for `initialize`'s `_meta.model`/
    /// `_meta.tools`/`_meta.configOptions` (see
    /// [`Self::advertised_config_options_meta`]'s doc). Neither
    /// `LoadSessionResponse` nor `ResumeSessionResponse` has a dedicated
    /// spec field for any of this -- `session/list`'s [`SessionInfo`] comes
    /// closest (`cwd`/`title`/`updatedAt`) but that shape only exists on
    /// the list response, not load/resume -- so a client that wants this
    /// on session restore has no other spec-compliant way to get it.
    ///
    /// `None` for a `session_id` that isn't currently in memory (should not
    /// happen in practice: call sites run this only after confirming the
    /// session exists/was restored) -- an empty map in that case, rather
    /// than failing the whole load/resume over a metadata nicety.
    ///
    /// `pub(crate)`: also used by [`crate::slash`]'s `/metadata` command,
    /// which surfaces this exact same data mid-session rather than only at
    /// `session/load`/`session/resume` time.
    pub(crate) async fn build_session_metadata_meta(
        state: &ServerState,
        session_id: &str,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut meta = serde_json::Map::new();
        // A brief, not the session: this runs on every load and resume, and the session
        // itself would be a copy of its whole history.
        let Ok(session) =
            state.session_manager.session_brief(&DriftSessionId(session_id.to_string())).await
        else {
            return meta;
        };

        meta.insert("sessionId".to_string(), serde_json::Value::String(session_id.to_string()));
        meta.insert("title".to_string(), serde_json::Value::String(session.name.clone()));
        // Read straight from persisted metadata (full RFC3339 precision),
        // the same source `session/list` uses, rather than reconstructing
        // from `Session.created_at`'s in-memory `u64` (whole seconds only)
        // -- the two used to diverge for exactly this reason, breaking the
        // "session/list must match session/load for the same session"
        // guarantee. Falls back to the `u64` reconstruction only for a
        // session with no persistent store at all (e.g.
        // `--no-session-persistence`), where there is nothing else to read.
        let created_at = match state
            .session_manager
            .get_persisted_metadata(&DriftSessionId(session_id.to_string()))
            .await
        {
            Some(persisted) => Some(serde_json::Value::String(persisted.created_at)),
            None => chrono::DateTime::from_timestamp(session.created_at as i64, 0)
                .map(|dt| serde_json::Value::String(dt.to_rfc3339())),
        };
        meta.insert("createdAt".to_string(), created_at.unwrap_or(serde_json::Value::Null));
        if let Some(cwd) = &session.cwd {
            meta.insert(
                "cwd".to_string(),
                serde_json::Value::String(cwd.to_string_lossy().into_owned()),
            );
        }
        meta.insert("messageCount".to_string(), serde_json::json!(session.message_count));

        // Timestamp of the most recent `Message::User` entry (the last
        // genuine user turn, as opposed to the last message of any kind --
        // an assistant reply or tool result would otherwise usually win and
        // be a less useful "when did the user last actually say something"
        // signal for a client's session picker).
        if let Some(ts) = session.last_user_message_at {
            meta.insert(
                "lastUserMessageAt".to_string(),
                serde_json::Value::String(ts.to_rfc3339()),
            );
        }
        // Timestamp of the single most recent message of any kind --
        // complements `lastUserMessageAt` with a plain "last activity at
        // all" signal (e.g. a long-running assistant/tool turn still in
        // flight when the client asks).
        if let Some(ts) = session.last_activity_at {
            meta.insert("lastActivityAt".to_string(), serde_json::Value::String(ts.to_rfc3339()));
        }

        meta.insert(
            "effectiveMode".to_string(),
            serde_json::Value::String(
                state.permissions.effective_mode(session_id).await.wire_id().to_string(),
            ),
        );
        meta.insert("tokenUsage".to_string(), serde_json::json!(session.token_usage));
        // This session's own `_cc.leafai/provider/set` override, if any, else the
        // server's startup default -- the same resolution
        // `AcpServer::effective_provider` uses to pick which provider a
        // turn actually generates with, so this can never disagree with
        // reality. Reported here (not just at `initialize`) so a client
        // can see the *current* model/credential mid-session even after a
        // switch, via `/metadata` or a fresh `session/load`/`session/resume`.
        let override_entry = state.provider_overrides.lock().await.get(session_id).cloned();
        let (model, api_key_suffix) = match override_entry {
            Some(over) => (over.model, over.api_key_suffix),
            None => (state.model.read().await.clone(), state.api_key_suffix.read().await.clone()),
        };
        if let Some(thinking) =
            Self::thinking_option(state, &DriftSessionId(session_id.to_string())).await
        {
            meta.insert("thinkingLevel".into(), thinking);
        }
        meta.insert("model".to_string(), serde_json::Value::String(model));
        meta.insert(
            "apiKeySuffix".to_string(),
            api_key_suffix.map(serde_json::Value::String).unwrap_or(serde_json::Value::Null),
        );

        meta
    }

    /// Sorted tool names for the initialize `_meta.tools` list: the tools a model is offered.
    ///
    /// Built by the same code that builds each request's tool list ([`Self::build_llm_tool_list`]),
    /// so the two cannot drift apart: registry tools, connected MCP servers' `server__tool` names,
    /// and the tools the turn loop intercepts (`plan`, `ask_user`, `delegate`, `code_exec` when
    /// `code_mode` is on, ...), minus whatever the worker policy forbids. Client-side tools are not
    /// included: they depend on the connected client's capabilities, which `initialize` is still
    /// negotiating. MCP listing failures are logged and skipped.
    async fn initialize_meta_tool_names(state: &ServerState) -> Vec<String> {
        let list = Self::build_llm_tool_list(state, None, SessionContext::test()).await;
        let mut names: Vec<String> = list
            .tools
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .map(|t| t.name.clone())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Connects the MCP servers supplied in an ACP `session/new` request into
    /// the shared client manager. Stdio and HTTP transports are supported;
    /// other transports and connection failures are logged and skipped so a
    /// bad server entry never fails session creation. A server whose name is
    /// already connected is left as-is.
    async fn connect_acp_mcp_servers(state: &ServerState, servers: &[McpServer]) {
        for server in servers {
            let result = match server {
                McpServer::Stdio(s) => {
                    state
                        .mcp_client_manager
                        .connect_stdio(
                            s.name.clone(),
                            s.command.to_string_lossy().to_string(),
                            s.args.clone(),
                        )
                        .await
                }
                McpServer::Http(h) => {
                    let auth_header = h
                        .headers
                        .iter()
                        .find(|hdr| hdr.name.eq_ignore_ascii_case("authorization"))
                        .map(|hdr| hdr.value.clone());
                    state
                        .mcp_client_manager
                        .connect_http(h.name.clone(), h.url.clone(), auth_header)
                        .await
                }
                other => {
                    warn!("Skipping ACP MCP server with unsupported transport: {:?}", other);
                    continue;
                }
            };
            match result {
                Ok(()) => info!("Connected ACP-provided MCP server"),
                Err(drift_tools::McpError::DuplicateServer(name)) => {
                    info!("ACP MCP server '{}' already connected; reusing", name);
                }
                Err(e) => warn!("Failed to connect ACP-provided MCP server: {}", e),
            }
        }
    }

    /// Connect MCP servers from config and start a background loop that
    /// reconciles connected servers whenever the config files change and
    /// retries servers whose connect failed.
    ///
    /// Performs one synchronous reconcile (the startup connect) before
    /// spawning the loop, so configured servers are available by the time
    /// this returns. Each pass through the loop: reload the config when a
    /// file's mtime changed (cheap `stat` otherwise), then work the
    /// connecting queue strictly one server at a time — no concurrent
    /// retries — with each connect bounded by [`MCP_CONNECT_TIMEOUT`]. After
    /// every pass (including when the queue is empty) the loop pauses for
    /// [`MCP_QUEUE_PAUSE`] before the next one.
    pub async fn start_mcp_config_polling(&self) {
        let manager = Arc::clone(&self.state.mcp_client_manager);
        let mut watch = McpConfigWatch::default();
        reconcile_mcp_config(&manager, &mut watch).await;
        tokio::spawn(async move {
            loop {
                reconcile_mcp_config(&manager, &mut watch).await;
                retry_pending_mcp_servers(&manager, &mut watch).await;
                tokio::time::sleep(MCP_QUEUE_PAUSE).await;
            }
        });
    }

    /// Streams `session_id`'s entire in-memory conversation history back to
    /// the client via `session/update` notifications, per ACP `session/load`
    /// semantics ("Stream the entire conversation history back to the client
    /// via notifications" -- see the protocol docs linked on
    /// [`LoadSessionRequest`]). Deliberately **not** called by
    /// `handle_resume_session`: the spec explicitly distinguishes the two --
    /// `session/resume` "resumes an existing session without returning
    /// previous messages (unlike `session/load`)" -- so resume only restores
    /// the in-memory `Session` (via [`Self::ensure_session`]) without ever
    /// replaying it to the client.
    ///
    /// Replays whatever the in-memory history currently holds -- i.e. after
    /// any compaction summaries have already collapsed older messages, but
    /// including every message that has *not yet* been compacted away. A
    /// message that was already dropped by a previous `/compact` is gone
    /// from history entirely (that's the whole point of compaction) and so
    /// is never replayed; this is not a gap in replay, it mirrors exactly
    /// what a fresh generation request to the model would see.
    ///
    /// Renders each stored message through the same `StoredMessage`
    /// conversion used for the on-disk JSONL format, so the mapping to ACP
    /// update kinds is one single source of truth rather than duplicating
    /// `aisdk::core::messages::Message` pattern matching here. Maps:
    /// - `System`/`Developer` -> not replayed (an implementation detail the
    ///   client never needs to see; the client already knows the agent has
    ///   *a* system prompt without needing its exact text streamed back).
    /// - `User` -> `UserMessageChunk`.
    /// - Plain assistant text/reasoning -> `AgentMessageChunk`/
    ///   `AgentThoughtChunk`.
    /// - A tool call (`ToolCall`/`ReasonedToolCall`, one or more calls) ->
    ///   one `ToolCall` update per call, `InProgress` (there is no
    ///   after-the-fact "this call already finished" status distinct from
    ///   its paired result, so the immediately following `Tool` message's
    ///   `ToolCallUpdate` is what actually reports its outcome).
    /// - `Tool` -> a `ToolCallUpdate` correlated by id, `Completed`/`Failed`.
    ///
    /// Best-effort throughout: a send failure for one message is logged and
    /// replay continues with the rest, matching `advertise_commands`'s
    /// failure handling immediately below.
    async fn replay_session_history(
        state: &ServerState,
        session_id: &DriftSessionId,
        connection: &ConnectionTo<Client>,
        page: Option<drift_core::history::HistoryPage>,
    ) {
        // Times only come with a page: a client that asked for none gets the
        // replay exactly as before.
        let (messages, times) = match page {
            Some(page) => (page.messages, page.times),
            None => match state.session_manager.get_messages(session_id).await {
                Ok(m) => (m, Vec::new()),
                Err(e) => {
                    warn!("Failed to load messages to replay for session {}: {}", session_id.0, e);
                    return;
                }
            },
        };

        let acp_session_id: SessionId = session_id.0.clone().into();
        let mut send = |update: SessionUpdate| {
            let notification = SessionNotification::new(acp_session_id.clone(), update);
            if let Err(e) = connection.send_notification(notification) {
                warn!("Failed to replay a session/update for session {}: {}", session_id.0, e);
            }
        };
        Self::replay_messages(state, session_id, &messages, &times, &mut send).await;
    }

    /// Renders `messages` (all of a session's history, or one page of it) as the
    /// `session/update`s a client is shown, handing each to `emit` in order. See
    /// [`Self::replay_session_history`] for how each kind of message is rendered.
    ///
    /// Gives way to other work every [`REPLAY_YIELD_EVERY`] messages: a long history is
    /// rendered on the connection's own task, and without that every other request on the
    /// connection would wait for the whole of it.
    pub(crate) async fn replay_messages(
        state: &ServerState,
        session_id: &DriftSessionId,
        messages: &[Message],
        times: &[chrono::DateTime<chrono::Utc>],
        emit: &mut (dyn FnMut(SessionUpdate) + Send),
    ) {
        let has_results = messages.iter().any(|m| matches!(m, Message::Tool(_)));
        // File changes persisted when the calls ran, keyed by tool-call id, so a
        // reloaded session shows the same diffs the live one did. Loaded once; a
        // missing or damaged file just means replay without diffs. Only a tool
        // result can carry one, so a page without results reads nothing.
        let mut changes: std::collections::HashMap<String, drift_tools::ChangeReport> =
            if has_results {
                state
                    .session_manager
                    .load_changes(session_id)
                    .await
                    .iter()
                    .filter_map(crate::tool_diff::from_record)
                    .collect()
            } else {
                Default::default()
            };
        // What `code_exec` scripts called, by script call id, in the order they ran. Only a
        // `code_exec` result has any, and the trajectory they are read from can be hundreds
        // of megabytes, so it is opened only for a page that holds one.
        let ran_script = messages.iter().any(
            |m| matches!(m, Message::Tool(t) if t.tool.name == drift_tools::CODE_EXEC_TOOL_NAME),
        );
        let mut script_calls = if ran_script {
            Self::script_calls_by_parent(
                state.session_manager.load_nested_trajectory(session_id).await,
            )
        } else {
            Default::default()
        };

        for (index, message) in messages.iter().enumerate() {
            if index > 0 && index % REPLAY_YIELD_EVERY == 0 {
                tokio::task::yield_now().await;
            }
            let mut send = |update: SessionUpdate| emit(stamped(update, times.get(index)));
            match StoredMessage::from(message) {
                StoredMessage::System { .. } => {}
                StoredMessage::User { content, media } => {
                    send(SessionUpdate::UserMessageChunk(ContentChunk::new(
                        create_text_content_block(content),
                    )));
                    for image in media.into_iter().filter(|m| m.mime_type.starts_with("image/")) {
                        send(SessionUpdate::UserMessageChunk(ContentChunk::new(
                            ContentBlock::Image(
                                agent_client_protocol::schema::v1::ImageContent::new(
                                    image.data,
                                    image.mime_type,
                                ),
                            ),
                        )));
                    }
                }
                StoredMessage::Assistant { content, reasoning } => {
                    if let Some(reasoning) = reasoning.filter(|r| !r.is_empty()) {
                        send(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            create_text_content_block(reasoning),
                        )));
                    }
                    if !content.is_empty() {
                        send(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            create_text_content_block(content),
                        )));
                    }
                }
                StoredMessage::ToolCall { tool_name, tool_call_id, input } => {
                    send(Self::replay_tool_call_update(&tool_name, &tool_call_id, input));
                }
                StoredMessage::ReasonedToolCall { text, reasoning, tool_calls, .. } => {
                    if !reasoning.is_empty() {
                        send(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            create_text_content_block(reasoning),
                        )));
                    }
                    if !text.is_empty() {
                        send(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            create_text_content_block(text),
                        )));
                    }
                    for call in tool_calls {
                        send(Self::replay_tool_call_update(
                            &call.tool_name,
                            &call.tool_call_id,
                            call.input,
                        ));
                    }
                }
                StoredMessage::Tool { tool_name, tool_call_id, output, error } => {
                    // The calls a script made ran before it finished, so they come first.
                    for call in script_calls.remove(&tool_call_id).unwrap_or_default() {
                        send(Self::replay_tool_call_update_under(
                            &call.tool_name,
                            &call.tool_call_id,
                            call.input,
                            Some(&tool_call_id),
                        ));
                        if let Some(done) = call.outcome {
                            send(SessionUpdate::ToolCallUpdate(Self::replayed_completion(
                                &call.tool_name,
                                &call.tool_call_id,
                                done.output,
                                done.error,
                                Some(&tool_call_id),
                                &mut changes,
                            )));
                        }
                    }
                    send(SessionUpdate::ToolCallUpdate(Self::replayed_completion(
                        &tool_name,
                        &tool_call_id,
                        output,
                        error,
                        None,
                        &mut changes,
                    )));
                }
            }
        }
    }

    /// The completed `tool_call_update` for a replayed call: its result, and the diff it made if
    /// one was kept (a failed call changed nothing, whatever may be on file).
    fn replayed_completion(
        tool_name: &str,
        tool_call_id: &str,
        output: serde_json::Value,
        error: Option<String>,
        parent: Option<&str>,
        changes: &mut std::collections::HashMap<String, drift_tools::ChangeReport>,
    ) -> ToolCallUpdate {
        let (status, content_value) = match error {
            Some(err_text) => (ToolCallStatus::Failed, serde_json::json!({ "error": err_text })),
            None => (ToolCallStatus::Completed, output),
        };
        let acp_id = acp_tool_call_id(&Some(tool_call_id.to_string()), tool_name);
        let change = changes.remove(acp_id.0.as_ref()).filter(|_| status != ToolCallStatus::Failed);
        let mut content = Vec::with_capacity(2);
        if let Some(diff) = change.as_ref().and_then(crate::tool_diff::diff_content) {
            content.push(diff);
        }
        content.push(ToolCallContent::Content(AcpContent::new(create_text_content_block(
            tool_result_text(&content_value),
        ))));
        let fields = ToolCallUpdateFields::new()
            .status(status)
            .title(tool_name.to_string())
            .content(content)
            .raw_output(content_value);
        let mut meta = tool_call_meta(tool_name);
        if let Some(extra) = change.as_ref().and_then(crate::tool_diff::diff_meta) {
            meta.extend(extra);
        }
        if let Some(parent) = parent {
            meta.insert(PARENT_TOOL_CALL_META_KEY.into(), parent.into());
        }
        ToolCallUpdate::new(acp_id, fields).meta(meta)
    }

    /// The calls `code_exec` scripts made, grouped under the script call that made them, each with
    /// its outcome if it finished, in the order they ran.
    fn script_calls_by_parent(
        events: Vec<TrajectoryEvent>,
    ) -> std::collections::HashMap<String, Vec<ReplayedScriptCall>> {
        let mut by_parent: std::collections::HashMap<String, Vec<ReplayedScriptCall>> =
            std::collections::HashMap::new();
        for event in events {
            match event {
                TrajectoryEvent::ToolUse {
                    tool_name,
                    arguments,
                    tool_call_id: Some(tool_call_id),
                    parent_tool_call_id: Some(parent),
                    ..
                } => by_parent.entry(parent).or_default().push(ReplayedScriptCall {
                    tool_name,
                    tool_call_id,
                    input: arguments,
                    outcome: None,
                }),
                TrajectoryEvent::ToolResult {
                    content,
                    is_error,
                    tool_call_id: Some(tool_call_id),
                    parent_tool_call_id: Some(parent),
                    ..
                } => {
                    let call = by_parent.get_mut(&parent).and_then(|calls| {
                        calls.iter_mut().find(|c| c.tool_call_id == tool_call_id)
                    });
                    if let Some(call) = call {
                        let error = is_error.then(|| tool_result_text(&content));
                        call.outcome = Some(ReplayedOutcome { output: content, error });
                    }
                }
                _ => {}
            }
        }
        by_parent
    }

    /// Builds the `ToolCall` (not `ToolCallUpdate`) session update announcing
    /// a replayed tool call, shared by both `StoredMessage::ToolCall` and
    /// `StoredMessage::ReasonedToolCall`'s per-call replay in
    /// [`Self::replay_session_history`].
    fn replay_tool_call_update(
        tool_name: &str,
        tool_call_id: &str,
        input: serde_json::Value,
    ) -> SessionUpdate {
        Self::replay_tool_call_update_under(tool_name, tool_call_id, input, None)
    }

    /// [`Self::replay_tool_call_update`] for a call a script made, nested under `parent`.
    fn replay_tool_call_update_under(
        tool_name: &str,
        tool_call_id: &str,
        input: serde_json::Value,
        parent: Option<&str>,
    ) -> SessionUpdate {
        let mut meta = tool_call_meta(tool_name);
        if let Some(parent) = parent {
            meta.insert(PARENT_TOOL_CALL_META_KEY.into(), parent.into());
        }
        let acp_call = AcpToolCall::new(
            acp_tool_call_id(&Some(tool_call_id.to_string()), tool_name),
            tool_name.to_string(),
        )
        .kind(map_tool_kind(tool_name))
        .status(ToolCallStatus::InProgress)
        .raw_input(input)
        .meta(meta);
        SessionUpdate::ToolCall(acp_call)
    }

    /// Sends the advertised slash-command list to the client for `session_id`.
    /// Best-effort: a send failure is logged, never fatal.
    fn advertise_commands(connection: &ConnectionTo<Client>, session_id: SessionId) {
        let notification = SessionNotification::new(
            session_id,
            SessionUpdate::AvailableCommandsUpdate(AvailableCommandsUpdate::new(
                crate::slash::command_specs(),
            )),
        );
        if let Err(e) = connection.send_notification(notification) {
            warn!("Failed to advertise slash commands: {}", e);
        }
    }

    /// Resolves `NewSessionRequest.cwd` into the absolute path this
    /// session's storage/metadata/tool-execution `cwd` should actually be.
    ///
    /// - Empty (a malformed/legacy client): falls back to the process's own
    ///   cwd, preserving the old single-directory behavior exactly.
    /// - Relative: joined against the process's own cwd, exactly how a
    ///   shell would resolve a relative path typed at that prompt. Without
    ///   this, a client-supplied `"."` (a real, valid ACP `cwd` -- see the
    ///   spec's own examples) would derive a nonsensical, non-absolute
    ///   project folder name via [`project_name_for_cwd`] instead of
    ///   resolving to the directory `.` actually refers to.
    /// - Already absolute: used as-is.
    fn resolve_new_session_cwd(requested: &std::path::Path) -> std::path::PathBuf {
        let process_cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        if requested.as_os_str().is_empty() {
            process_cwd
        } else if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            process_cwd.join(requested)
        }
    }

    /// Handles new session request.
    async fn handle_new_session(
        state: ServerState,
        req: NewSessionRequest,
        responder: agent_client_protocol::Responder<NewSessionResponse>,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
    ) {
        // Validate an explicitly requested project directory before any session,
        // MCP connection, memory, or on-disk storage is created. The empty cwd
        // fallback remains for legacy ACP clients that legitimately omit it;
        // Drift Web now always sends an explicit selected folder.
        let requested_project_id = req
            .meta
            .as_ref()
            .and_then(|m| m.get("projectId").or_else(|| m.get("project_id")))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string);

        let (cwd, validated_project_id, project_config) =
            if let Some(ref project_id) = requested_project_id {
                let store = match crate::projects::project_store(&state) {
                    Ok(s) => s,
                    Err(e) => {
                        let _ = responder.respond_with_error(e);
                        return;
                    }
                };
                let owner = epoch.owner().map(str::to_string);
                let pid = project_id.clone();
                let record =
                    match tokio::task::spawn_blocking(move || store.get(owner.as_deref(), &pid))
                        .await
                    {
                        Ok(Ok(rec)) => rec,
                        Ok(Err(e)) => {
                            let _ =
                                responder.respond_with_error(AcpError::new(-32602, e.to_string()));
                            return;
                        }
                        Err(e) => {
                            let _ = responder
                                .respond_with_error(AcpError::internal_error().data(e.to_string()));
                            return;
                        }
                    };
                if record.archived {
                    let _ = responder.respond_with_error(AcpError::new(
                        -32602,
                        "cannot create session for archived project",
                    ));
                    return;
                }
                let project_cwd = match tokio::fs::canonicalize(&record.canonical_dir).await {
                    Ok(path) if path.is_dir() => path,
                    _ => {
                        let _ = responder.respond_with_error(AcpError::new(
                            -32602,
                            "project folder must be an existing, accessible directory",
                        ));
                        return;
                    }
                };
                let trimmed_req_cwd = req.cwd.to_string_lossy().trim().to_string();
                if !trimmed_req_cwd.is_empty() {
                    let req_canon = match tokio::fs::canonicalize(&req.cwd).await {
                        Ok(path) => path,
                        Err(_) => {
                            let _ = responder.respond_with_error(AcpError::new(
                                -32602,
                                "projectId does not match requested cwd",
                            ));
                            return;
                        }
                    };
                    if req_canon != project_cwd {
                        let _ = responder.respond_with_error(AcpError::new(
                            -32602,
                            "projectId does not match requested cwd",
                        ));
                        return;
                    }
                }
                (project_cwd, Some(record.id), record.config)
            } else {
                let requested_cwd = Self::resolve_new_session_cwd(&req.cwd);
                let resolved = match tokio::fs::canonicalize(&requested_cwd).await {
                    Ok(path) if path.is_dir() => path,
                    _ => {
                        let _ = responder.respond_with_error(AcpError::new(
                            -32602,
                            "project folder must be an existing, accessible directory",
                        ));
                        return;
                    }
                };
                let mut matched_config = None;
                if let Ok(store) = crate::projects::project_store(&state) {
                    let owner = epoch.owner().map(str::to_string);
                    let resolved_str = resolved.to_string_lossy().into_owned();
                    if let Ok(Ok(Some(record))) = tokio::task::spawn_blocking(move || {
                        store.find_by_canonical_dir(owner.as_deref(), &resolved_str)
                    })
                    .await
                    {
                        if record.archived {
                            let _ = responder.respond_with_error(AcpError::new(
                                -32602,
                                "cannot create session for archived project",
                            ));
                            return;
                        }
                        matched_config = record.config;
                    }
                }
                (resolved, None, matched_config)
            };
        Self::connect_acp_mcp_servers(&state, &req.mcp_servers).await;

        // This session's OWN working directory, from the standard ACP
        // `NewSessionRequest.cwd` field -- resolved BEFORE creating the
        // session (not patched on afterward via `set_session_cwd`) because
        // it now also decides the session's ON-DISK STORAGE location, not
        // just its recorded metadata: `create_session_for_cwd` stores the
        // session under the project folder derived from `cwd` itself,
        // rather than always under the serving process's own launch-time
        // project (see that method's doc for the bug this fixes -- a
        // process running with cwd `a/`, asked to create a session for
        // `a/b/`, used to silently store it under `a/`'s project folder
        // instead of `a/b/`'s). `session/load`/`session/resume` must NEVER
        // relocate an existing session's cwd after creation -- see
        // `SessionManager::set_session_cwd`'s doc for why: a session's
        // on-disk storage path is fixed at creation, so moving `cwd` later
        // would desync it from the directory its history actually belongs
        // to.
        let session = if let Some(workflow) = state.workflow_definition.clone() {
            state
                .session_manager
                .create_session_with_workflow_for_cwd(
                    "ACP Session".to_string(),
                    workflow,
                    cwd.clone(),
                )
                .await
        } else {
            state
                .session_manager
                .create_session_for_cwd("ACP Session".to_string(), cwd.clone())
                .await
        };

        state.memory.new_session(&cwd, &session.id.0).await;

        // Inject the active agent's system prompt with layered memory. Tool
        // documentation is synced to the provider lazily, at the first
        // actual generation call (see `call_provider`'s doc) rather than
        // here via a standalone `provider.lock().await` -- the default
        // provider is shared across every session with no explicit
        // override, so locking it here would contend with another
        // session's already-running turn for no reason: this handler
        // doesn't generate anything itself.
        let mut full_system_prompt =
            Self::build_default_system_prompt(&state, &DriftSessionId(session.id.0.clone())).await;
        if let Some(ref cfg) = project_config
            && let Some(ref instructions) = cfg.instructions
            && !instructions.trim().is_empty()
        {
            full_system_prompt.push_str("\n\n## Project instructions\n");
            full_system_prompt.push_str(instructions.trim());
        }
        state
            .session_manager
            .add_message(
                &DriftSessionId(session.id.0.clone()),
                Message::System(full_system_prompt.as_str().into()),
            )
            .await
            .ok();
        info!("Creating new session: {}", session.id.0);

        // The creator owns the session from this instant. Leaving it to
        // whichever connection attaches first would let another user claim a
        // session in the gap between its creation and its creator's first
        // prompt, and from then on receive (and answer) its approvals.
        state.connections.claim(&session.id.0, &epoch);
        if epoch.is_peer() {
            state.connections.share_session(&session.id.0, epoch.owner(), true).await;
        }
        state.connections.insert(session.id.0.clone(), epoch, connection.clone()).await;

        if let Some(ref pid) = validated_project_id {
            let sid = DriftSessionId(session.id.0.clone());
            if let Some(store) = state.session_manager.session_store(&sid).await
                && let Ok(mut meta) = store.load_metadata()
            {
                meta.project_id = Some(pid.clone());
                let _ = store.write_metadata(&meta);
            }
        }
        run_session_start_hook(&state.hooks, &DriftSessionId(session.id.0.clone()), "new").await;

        let mode_state = Self::build_session_mode_state(&state, &session.id.0).await;
        let acp_session_id: SessionId = session.id.0.clone().into();
        let mut response = NewSessionResponse::new(acp_session_id.clone()).modes(Some(mode_state));
        if let Some(thinking) =
            Self::thinking_option(&state, &DriftSessionId(acp_session_id.0.to_string())).await
        {
            response =
                response.meta(serde_json::Map::from_iter([("thinkingLevel".into(), thinking)]));
        }
        let _ = responder.respond(response);
        Self::advertise_commands(&connection, acp_session_id);
    }

    /// Ensures a session exists in memory: restores it from disk if persisted,
    /// otherwise creates a fresh session so the client can continue.
    async fn ensure_session(state: &ServerState, raw_id: &str) {
        let session_id = DriftSessionId(raw_id.to_string());

        // Try restoring from disk; if not found, create a fresh session. Another request may
        // be restoring the same session at this moment: it is then reported as already
        // loaded, never as missing, so a saved session is not taken for a new one.
        let outcome = state.session_manager.load_session(&session_id).await;
        if outcome == drift_core::LoadOutcome::AlreadyLoaded {
            Self::ensure_system_message(state, &session_id).await;
            return;
        }
        if outcome == drift_core::LoadOutcome::Restored {
            // A session persisted before a turn crashed mid-flight (e.g. the
            // provider process was killed before `save_messages` ran at
            // turn-end) can be missing its system message entirely, since
            // only user/assistant/tool messages that made it to disk before
            // the crash are restored. Sending a follow-up request with no
            // system block at all — not just a missing agent prompt, but the
            // OAuth-mandated identity string for Sonnet-5 bearer auth — gets
            // rejected by Anthropic's OAuth gate check, which surfaces
            // (confusingly) as an HTTP 429 rather than 400/401. Backfill the
            // system message here so a resumed session is never sent without
            // one.
            Self::ensure_system_message(state, &session_id).await;
            run_session_start_hook(&state.hooks, &session_id, "resume").await;
            return;
        }

        if let Some(workflow) = state.workflow_definition.clone() {
            state
                .session_manager
                .create_session_with_id_and_workflow(raw_id, "ACP Session".to_string(), workflow)
                .await;
        } else {
            state.session_manager.create_session_with_id(raw_id, "ACP Session".to_string()).await;
        }

        // No explicit ACP `cwd` request is available on this
        // create-if-absent path (reached from `session/prompt`,
        // `set_mode`, `set_config_option` for a session id the client
        // never actually ran `session/new` for) -- `Session.cwd` is
        // deliberately left `None`, so `make_session_context` falls back
        // to the process cwd, matching the historical single-directory
        // behavior for this edge case.
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        state.memory.new_session(&cwd, raw_id).await;

        Self::ensure_system_message(state, &session_id).await;
        run_session_start_hook(&state.hooks, &session_id, "new").await;
    }

    /// Injects the active agent's system prompt (with layered memory) into
    /// `session_id` if its in-memory message history has no `System` message.
    /// No-op when one is already present.
    ///
    /// Every provider builds its request straight from this history, so a
    /// session missing a system message sends every subsequent provider
    /// request with no system prompt at all — for Anthropic's OAuth-bearer
    /// path specifically, that also omits the identity string Sonnet-5's
    /// OAuth gate check requires on every request, which gets rejected with
    /// HTTP 429 rather than a more diagnosable 400/401.
    ///
    /// This can legitimately happen on session restore: a session whose most
    /// recent turn crashed (process killed, panic) before reaching the
    /// end-of-turn `save_messages` call restores with only whatever had been
    /// persisted before that — possibly no system message at all, if the
    /// crash happened within the session's first turn.
    ///
    /// Deliberately does NOT touch the provider's tool-documentation binding
    /// (previously did, via its own `provider.lock().await`): that binding
    /// is re-synced on every actual generation call instead (see
    /// `call_provider`'s doc), so doing it here too would only add a second,
    /// redundant contender for the same provider mutex an already-running
    /// turn holds locked for its entire LLM HTTP round-trip -- this function
    /// runs unconditionally on every `session/prompt`, including ones that
    /// turn out to be slash commands and never reach a provider call at all,
    /// so contending for that lock here made every such request visibly
    /// stall behind an unrelated in-flight generation.
    async fn ensure_system_message(state: &ServerState, session_id: &DriftSessionId) {
        let has_system = state
            .session_manager
            .get_messages(session_id)
            .await
            .map(|msgs| msgs.iter().any(|m| matches!(m, Message::System(_))))
            .unwrap_or(false);

        if !has_system {
            tracing::warn!(
                "Session {} has no system message in its history (likely restored from a \
                 turn that never completed persistence); injecting the active agent's \
                 system prompt before the next request",
                session_id.0
            );
            let memory_text = state.memory.as_layered_prompt().await;
            let full_system_prompt = format!(
                "{}{}",
                state.base_system_prompt(),
                if memory_text.is_empty() { String::new() } else { format!("\n\n{memory_text}") },
            );
            state
                .session_manager
                .add_message(session_id, Message::System(full_system_prompt.as_str().into()))
                .await
                .ok();
        }
    }

    /// Replaces `session_id`'s active system prompt with `new_prompt`, for
    /// `/agent:<plugin>:<agent>` mid-session agent switching. Replaces every
    /// leading `Message::System` entry (there is normally exactly one) with
    /// a single new one; the rest of the history (and its compactable
    /// flags/timestamps) is left untouched, so the switch does not discard
    /// conversation context — only the instructions governing it change for
    /// subsequent turns.
    pub(crate) async fn switch_session_system_prompt(
        state: &ServerState,
        session_id: &DriftSessionId,
        new_prompt: &str,
    ) -> Result<(), drift_core::CoreError> {
        state.session_manager.switch_system_prompt(session_id, new_prompt).await
    }

    /// Builds the full default system prompt injected for a brand-new
    /// session: the active agent's base `system_prompt`, the project
    /// layout, and (when present) the layered memory prompt. This is the
    /// canonical "built-in" prompt an empty/blank
    /// `session/set_config_option` `system_prompt` value reverts to (see
    /// [`Self::SYSTEM_PROMPT_CONFIG_ID`]'s handling in
    /// [`Self::handle_set_config_option`]), so clearing a custom override
    /// restores exactly what a fresh `session/new` would have produced,
    /// not an empty string.
    ///
    /// The project layout is the *session's* working directory
    /// (see [`session_project_layout`]), so the session must already exist
    /// in the manager when this is called.
    async fn build_default_system_prompt(
        state: &ServerState,
        session_id: &DriftSessionId,
    ) -> String {
        let memory_text = state.memory.as_layered_prompt().await;
        let layout = session_project_layout(state, session_id).await;
        format!(
            "{}\n\n{layout}{}",
            state.base_system_prompt(),
            if memory_text.is_empty() { String::new() } else { format!("\n\n{memory_text}") },
        )
    }

    /// Handles session load request — restores an *existing* session from disk.
    ///
    /// Per ACP `session/load` semantics, the session must already exist; an
    /// unknown ID is an error rather than an implicit create. (Create-if-absent
    /// behavior is reserved for `session/resume`, `session/prompt`, `set_mode`,
    /// and `set_config_option`, which call [`ensure_session`].)
    ///
    /// Deliberately never calls `SessionManager::set_session_cwd`, even
    /// though `LoadSessionRequest` carries its own `cwd` field: a session's
    /// working directory is fixed at `session/new` and its on-disk storage
    /// path is derived from that *creation-time* project directory. A
    /// client's `cwd` here is expected to already match the session's
    /// original value; it is not a mechanism to relocate an existing
    /// session, and honoring it as one would desync the session from the
    /// directory its history actually belongs to without moving its
    /// storage path to match. See
    /// [`drift_core::session::SessionManager::set_session_cwd`]'s doc.
    async fn handle_load_session(
        state: ServerState,
        req: LoadSessionRequest,
        responder: agent_client_protocol::Responder<LoadSessionResponse>,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
    ) {
        let raw_id: String = req.session_id.0.to_string();
        let history = match crate::session_history::LoadHistory::from_meta(req.meta.as_ref()) {
            Ok(history) => history,
            Err(reason) => {
                let _ = responder.respond_with_error(AcpError::invalid_params().data(reason));
                return;
            }
        };

        // An automatic tab must never restore a session closed after the poll.
        let active_only = req
            .meta
            .as_ref()
            .and_then(|m| m.get("cc.leafai/activeOnly"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        let accessible = state.connections.permits(&raw_id, &epoch)
            && if active_only {
                state.session_manager.session_exists(&DriftSessionId(raw_id.clone())).await
            } else {
                Self::session_loadable(&state, &raw_id).await
            };
        if !accessible {
            let _ = responder.respond_with_error(AcpError::new(
                -32602,
                format!("session not found: {}", raw_id),
            ));
            return;
        }

        // Register this connection for live `session/update` fan-out, same
        // as `handle_prompt_request` does -- a client that loads a session
        // to watch it (never sending its own `session/prompt`, e.g. a
        // second client attached purely to observe a turn another client
        // is driving) must still receive that turn's live notifications,
        // not just this one-time history replay below. Previously only
        // `session/prompt` registered a connection, so a load-only/attach
        // client saw the replayed history and then nothing ever again
        // regardless of how much real activity followed.
        if !state.connections.insert(raw_id.clone(), epoch.clone(), connection.clone()).await {
            let _ = responder
                .respond_with_error(AcpError::new(-32602, "session not found or not accessible"));
            return;
        }

        let mode_state = Self::build_session_mode_state(&state, &raw_id).await;
        let mut meta = Self::build_session_metadata_meta(&state, &raw_id).await;
        let session_id = DriftSessionId(raw_id);
        if let Some(history) = history.as_ref().filter(|history| history.inline) {
            let inline = Self::inline_history(&state, &session_id, history).await;
            meta.insert(crate::session_history::HISTORY_META_KEY.to_string(), inline);
            let response = LoadSessionResponse::new().modes(Some(mode_state)).meta(Some(meta));
            let _ = responder.respond(response);
            Self::advertise_commands(&connection, req.session_id);
            return;
        }
        // A client that asked for a limit is replayed one page, the end of the history, and
        // told where it starts so it can fetch what came before (`_cc.leafai/session/history`).
        // Taken once, here: the response describes exactly the messages that are replayed.
        let page = match &history {
            Some(history) => state
                .session_manager
                .history_page(&session_id, history.range(), history.limit)
                .await
                .ok(),
            None => None,
        };
        if let Some(page) = &page {
            meta.insert(
                crate::session_history::HISTORY_META_KEY.to_string(),
                serde_json::Value::Object(crate::session_history::page_details(page)),
            );
        }
        let replay_first = req
            .meta
            .as_ref()
            .and_then(|meta| meta.get("cc.leafai/replayBeforeResponse"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        let response = LoadSessionResponse::new().modes(Some(mode_state)).meta(Some(meta));
        // Preserve response-first behavior for existing clients; peer tools
        // explicitly request a response after replay so history can be captured
        // with a precise completion boundary, not a timeout heuristic.
        if replay_first {
            Self::replay_session_history(&state, &session_id, &connection, page).await;
            let _ = responder.respond(response);
            Self::advertise_commands(&connection, req.session_id);
            return;
        }
        let _ = responder.respond(response);
        Self::advertise_commands(&connection, req.session_id.clone());

        // Per ACP `session/load` semantics: stream the (not-yet-compacted)
        // conversation history back to the client via notifications -- all of
        // it unless the client asked for a limit. `session/resume` deliberately
        // does not do this -- see `replay_session_history`'s doc comment.
        Self::replay_session_history(&state, &session_id, &connection, page).await;
    }

    /// The history of a `session/load` that wants it in the response: what came after the
    /// message the client names (`resumed`), or the newest page if it names none, the message
    /// is gone, or too much has happened since.
    async fn inline_history(
        state: &ServerState,
        session_id: &DriftSessionId,
        request: &crate::session_history::LoadHistory,
    ) -> serde_json::Value {
        let manager = &state.session_manager;
        let missed = match &request.after {
            Some(cursor) => {
                let limit = crate::session_history::MAX_HISTORY_LIMIT;
                manager
                    .history_page(session_id, drift_core::HistoryRange::After(cursor), limit)
                    .await
                    .ok()
            }
            None => None,
        };
        let resumed = missed.is_some();
        let page = match missed {
            Some(page) => page,
            None => match manager.history_page(session_id, request.range(), request.limit).await {
                Ok(page) => page,
                Err(_) => return serde_json::Value::Null,
            },
        };
        let mut updates = Vec::new();
        Self::replay_messages(state, session_id, &page.messages, &page.times, &mut |update| {
            updates.push(update)
        })
        .await;
        let mut details = crate::session_history::page_details(&page);
        details.insert("resumed".into(), serde_json::json!(resumed));
        details.insert("updates".into(), serde_json::json!(updates));
        serde_json::Value::Object(details)
    }

    /// Handles `_cc.leafai/session/history`: the page of a session's history before a cursor.
    async fn handle_session_history(
        state: &ServerState,
        message: Dispatch,
        epoch: &ConnectionEpoch,
    ) {
        let Dispatch::Request(request, responder) = message else { return };
        let result = Self::session_history(state, request.params(), epoch).await;
        if let Err(error) = responder.respond_with_result(result) {
            tracing::warn!("session history response failed: {error}");
        }
    }

    /// One page of history, rendered as the same `session/update`s a `session/load` replays,
    /// but returned in the response: a client puts them in front of what it already shows,
    /// and must be able to tell them from updates of a turn that is running meanwhile.
    ///
    /// Only for a session this connection has loaded (or resumed, or prompted) and may still
    /// access. That is no more than `session/load` itself hands out, and it never brings a
    /// session into memory.
    async fn session_history(
        state: &ServerState,
        params: &serde_json::Value,
        epoch: &ConnectionEpoch,
    ) -> Result<serde_json::Value, AcpError> {
        let request = crate::session_history::PageRequest::from_params(params)
            .map_err(|reason| AcpError::invalid_params().data(reason))?;
        let not_loaded = || AcpError::new(-32602, "session not found or not loaded here");
        if !state.connections.permits(&request.session_id, epoch)
            || !state.connections.is_attached(&request.session_id, epoch).await
        {
            return Err(not_loaded());
        }
        let session_id = DriftSessionId(request.session_id.clone());
        let page = state
            .session_manager
            .history_page(&session_id, request.range(), request.limit)
            .await
            .map_err(|error| match error {
                // The message the client named was folded into a summary by a compaction
                // since. Told apart from the other failures so it can load the session again.
                drift_core::CoreError::HistoryCursorNotFound => {
                    AcpError::new(-32602, "history cursor not found")
                        .data(serde_json::json!({ "reason": "cursor_not_found" }))
                }
                _ => not_loaded(),
            })?;

        let mut updates = Vec::new();
        Self::replay_messages(state, &session_id, &page.messages, &page.times, &mut |update| {
            updates.push(update)
        })
        .await;
        let mut result = crate::session_history::page_details(&page);
        result.insert("sessionId".into(), serde_json::json!(request.session_id));
        result.insert(
            "updates".into(),
            serde_json::to_value(updates).map_err(|_| AcpError::internal_error())?,
        );
        Ok(serde_json::Value::Object(result))
    }

    /// Returns whether a session with `raw_id` can be loaded: it is already in
    /// memory, or it could be restored from disk. Restoring brings it into
    /// memory as a side effect, but an unknown ID is never created here — that
    /// is what distinguishes `session/load` from the create-if-absent paths.
    async fn session_loadable(state: &ServerState, raw_id: &str) -> bool {
        state.session_manager.ensure_loaded(&DriftSessionId(raw_id.to_string())).await
    }

    /// Handles session resume request — restores a session so execution can continue.
    ///
    /// Like `handle_load_session`, deliberately never calls
    /// `SessionManager::set_session_cwd` even though `ResumeSessionRequest`
    /// carries its own `cwd` field -- see that handler's doc comment for
    /// why a session's working directory is fixed at `session/new` and
    /// must never be changed on a later resume.
    async fn handle_resume_session(
        state: ServerState,
        req: ResumeSessionRequest,
        responder: agent_client_protocol::Responder<ResumeSessionResponse>,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
    ) {
        let raw_id: String = req.session_id.0.to_string();
        info!("Resuming session: {}", raw_id);
        let was_active =
            state.session_manager.session_exists(&DriftSessionId(raw_id.clone())).await;
        if !state.connections.permits(&raw_id, &epoch)
            || !Self::session_loadable(&state, &raw_id).await
        {
            let _ = responder
                .respond_with_error(AcpError::new(-32602, "session not found or not accessible"));
            return;
        }
        Self::ensure_system_message(&state, &DriftSessionId(raw_id.clone())).await;
        if !was_active {
            run_session_start_hook(&state.hooks, &DriftSessionId(raw_id.clone()), "resume").await;
        }
        // Register this connection for live `session/update` fan-out --
        // see `handle_load_session`'s matching comment for why a
        // resume-only client (never sending its own `session/prompt`) must
        // still be attached to receive another connection's live turns.
        if !state.connections.insert(raw_id.clone(), epoch.clone(), connection.clone()).await {
            let _ = responder
                .respond_with_error(AcpError::new(-32602, "session not found or not accessible"));
            return;
        }
        let mode_state = Self::build_session_mode_state(&state, &raw_id).await;
        let meta = Self::build_session_metadata_meta(&state, &raw_id).await;
        let _ = responder
            .respond(ResumeSessionResponse::new().modes(Some(mode_state)).meta(Some(meta)));
        Self::advertise_commands(&connection, req.session_id.clone());
    }

    pub(crate) fn local_prompt_access(
        state: &ServerState,
        source: &str,
        target: &str,
        depth: u32,
    ) -> bool {
        let source_owner = state.connections.approvals().owner_of(source).flatten();
        let target_owner = state.connections.approvals().owner_of(target).flatten();
        if source_owner != target_owner {
            return false;
        }
        if depth > 0 {
            let epoch = ConnectionEpoch::new(ConnectionMeta::new(source_owner));
            return state.connections.shared_with(target, &epoch);
        }
        true
    }

    async fn handle_enqueue(
        state: &ServerState,
        message: Dispatch,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
    ) {
        let Dispatch::Request(request, responder) = message else {
            return;
        };
        let params = request.params;
        let result = async {
            let id = params
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| AcpError::invalid_params().data("sessionId is required"))?;
            let prompt = params
                .get("prompt")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| AcpError::invalid_params().data("prompt is required"))?;
            let notify = params
                .get("notify")
                .map(|v| v.as_bool().ok_or_else(AcpError::invalid_params))
                .transpose()?
                .unwrap_or(true);
            state.connections.enter_peer_mode(&epoch).await;
            if !state.connections.permits(id, &epoch) || !Self::session_loadable(state, id).await {
                return Err(AcpError::new(-32602, "session not found or not accessible"));
            }
            let sid = DriftSessionId(id.to_string());
            let (request_id, completion) = Self::enqueue_message(
                state.clone(),
                sid,
                prompt.to_string(),
                "peer".into(),
                1,
                Some(epoch.clone()),
                None,
            )
            .map_err(|e| AcpError::new(-32602, e))?;
            Ok((request_id, completion, notify))
        }
        .await;
        match result {
            Err(e) => {
                let _ = responder.respond_with_result(Err(e));
            }
            Ok((id, _, true)) => {
                let _ = responder.respond_with_result(Ok(
                    serde_json::json!({"status":"accepted","request_id":id}),
                ));
            }
            Ok((_, completion, false)) => {
                // Do not block dispatch: the same connection must be able to
                // send cancel while this RPC waits. The accepted turn lives
                // independently of this connection and its response waiter.
                let _ = connection.spawn(async move {
                    let value =
                        completion.await.map_err(|_| AcpError::new(-32603, "queued turn failed"));
                    let _ = responder.respond_with_result(value);
                    Ok::<(), AcpError>(())
                });
            }
        }
    }

    /// Accept a literal message from another session, remote peer, or input
    /// source. The worker is independent of the caller and shares the same
    /// FIFO admission and cancellation registry as ordinary ACP turns.
    pub(crate) fn enqueue_message(
        state: ServerState,
        session: DriftSessionId,
        prompt: String,
        source: String,
        depth: u32,
        epoch: Option<ConnectionEpoch>,
        local_source: Option<String>,
    ) -> Result<(String, tokio::sync::oneshot::Receiver<serde_json::Value>), String> {
        if prompt.trim().is_empty() || prompt.len() > 256 * 1024 {
            return Err("prompt must be nonempty and at most 256 KiB".into());
        }
        let local_owner = local_source
            .as_ref()
            .map(|sender| state.connections.approvals().owner_of(sender).flatten());
        let ticket = if source == "input" || source == "client-insert" {
            state.connections.prompts.insert(&session.0, &source)?
        } else {
            state.connections.prompts.enqueue(&session.0, &source)?
        };
        let request_id = ticket.id().to_string();
        let id = request_id.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            use futures::FutureExt;
            let lock = state.session_manager.turn_guard(&session).await;
            let Some(_guard) = ticket.begin(lock).await else {
                let _ = tx.send(serde_json::json!({"status":"cancelled","request_id":id,"stop_reason":"cancelled","text":""}));
                return;
            };
            let allowed = epoch.as_ref().is_none_or(|e| state.connections.permits(&session.0, e))
                && local_owner.as_ref().is_none_or(|owner| {
                    let target_owner = state.connections.approvals().owner_of(&session.0).flatten();
                    if *owner != target_owner {
                        return false;
                    }
                    if depth > 0 {
                        let epoch = ConnectionEpoch::new(ConnectionMeta::new(owner.clone()));
                        state.connections.shared_with(&session.0, &epoch)
                    } else {
                        true
                    }
                });
            if !allowed || !state.session_manager.session_exists(&session).await {
                let _ = tx.send(serde_json::json!({"status":"rejected","request_id":id,"error":"session not found or not accessible"}));
                return;
            }
            let _depth = crate::agent_conn::BrotherDepthGuard::enter(&session.0, depth);
            let cancel = _guard.token();
            state.cancellations.lock().await.insert(session.0.clone(), cancel.clone());
            let (stream_sink, stream_handle) = Self::session_stream(&state, &session.0);
            let turn = async {
                let ctx = Self::make_session_context(&state, &session).await;
                state.memory.new_session(&ctx.cwd, &session.0).await;
                Self::ensure_system_message(&state, &session).await;
                let prompt = run_user_prompt_submit_hook(&state.hooks, &session, &ctx.cwd, &prompt)
                    .await
                    .map_err(AcpServerError::Internal)?;
                let prompt = if let Some(sender) = local_source {
                    format!("[Message from local session {sender}]\n{prompt}")
                } else if epoch.is_some() {
                    format!("[Message from remote Drift peer]\n{prompt}")
                } else {
                    prompt
                };
                state
                    .session_manager
                    .add_message(&session, Message::User(prompt.clone().into()))
                    .await?;
                let _ = state
                    .session_manager
                    .record_event(
                        &session,
                        TrajectoryEvent::User {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            content: prompt.clone(),
                        },
                    )
                    .await;
                if source != "input" {
                    broadcast_session_update(
                        &state,
                        &session.0,
                        SessionUpdate::UserMessageChunk(ContentChunk::new(
                            create_text_content_block(prompt),
                        )),
                    )
                    .await;
                }
                let mode = state.permissions.effective_mode(&session.0).await;
                let (prompter, user_prompter) =
                    Self::background_turn_prompters(&state, &session.0, mode);
                let session_data = state.session_manager.session_brief(&session).await?;
                if let Some(workflow) = session_data.workflow {
                    Self::run_workflow(state.clone(), &session.0, &workflow, prompter).await
                } else {
                    Self::run_tool_calling_loop(
                        state.clone(),
                        &session,
                        stream_sink.clone(),
                        None,
                        prompter,
                        user_prompter,
                    )
                    .await
                }
            };
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => None,
                r = std::panic::AssertUnwindSafe(turn).catch_unwind() => Some(r.unwrap_or_else(|p|Err(AcpServerError::Internal(format!("queued turn panicked: {}",panic_message(p.as_ref())))))),
            };
            remove_cancel_token_if_same(&state.cancellations, &session.0, &cancel).await;
            drop(stream_sink);
            if let Some(handle) = stream_handle {
                let _ = handle.await;
            }

            let _ = state.session_manager.save_messages(&session).await;
            let payload = match result {
                None => {
                    serde_json::json!({"status":"cancelled","request_id":id,"stop_reason":"cancelled","text":""})
                }
                Some(Ok(text)) => {
                    if !state.stream
                        || state
                            .session_manager
                            .session_brief(&session)
                            .await
                            .is_ok_and(|s| s.workflow.is_some())
                    {
                        broadcast_session_update(
                            &state,
                            &session.0,
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                create_text_content_block(text.clone()),
                            )),
                        )
                        .await;
                    }
                    serde_json::json!({"status":"completed","request_id":id,"stop_reason":"end_turn","text":text})
                }
                Some(Err(error)) => {
                    serde_json::json!({"status":"failed","request_id":id,"error":error.to_string()})
                }
            };
            for client in state.connections.fanout(&session.0).await {
                if let Ok(notification) = agent_client_protocol::UntypedMessage::new(
                    "_cc.leafai/session/queueComplete",
                    serde_json::json!({"sessionId":session.0,"request_id":id,"status":payload["status"]}),
                ) {
                    let _ = client.send_notification(notification);
                }
            }
            let _ = tx.send(payload);
        });
        Ok((request_id, rx))
    }

    /// The attachment extension is deliberately not a load/resume alias.
    async fn handle_session_attachment(
        state: &ServerState,
        message: Dispatch,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
    ) {
        let Dispatch::Request(request, responder) = message else { return };
        let attach = request.method() == SESSION_ATTACH_METHOD;
        let result =
            Self::session_attachment(state, request.params, connection, &epoch, attach).await;
        if let Err(error) = responder.respond_with_result(result) {
            tracing::warn!("session attachment response failed: {error}");
        }
    }

    async fn session_attachment(
        state: &ServerState,
        params: serde_json::Value,
        connection: ConnectionTo<Client>,
        epoch: &ConnectionEpoch,
        attach: bool,
    ) -> Result<serde_json::Value, AcpError> {
        let id = params
            .get("sessionId")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| AcpError::invalid_params().data("sessionId is required"))?;
        if !state.session_manager.session_exists(&DriftSessionId(id.to_string())).await
            || !state.connections.shared_with(id, epoch)
            || !state.connections.can_observe(id, epoch)
        {
            return Err(AcpError::new(-32602, "session is not active or not accessible"));
        }
        let (attached, detached, count) = if attach {
            state.connections.enter_peer_mode(epoch).await;
            let count =
                state.connections.attach_observer(id, epoch, connection).await.ok_or_else(
                    || AcpError::new(-32602, "session is not active or not accessible"),
                )?;
            (true, false, count)
        } else {
            let (removed, count) = state.connections.detach_session(id, epoch).await;
            (false, removed, count)
        };
        let running =
            state.cancellations.lock().await.get(id).is_some_and(|token| !token.is_cancelled());
        Ok(serde_json::json!({"sessionId":id,"attached":attached,"detached":detached,
            "running":running,"connectionCount":count}))
    }

    /// Handles session close request — persists final state and removes from memory.
    async fn handle_close_session(
        state: ServerState,
        req: CloseSessionRequest,
        responder: agent_client_protocol::Responder<CloseSessionResponse>,
        epoch: ConnectionEpoch,
    ) {
        let session_id = DriftSessionId(req.session_id.0.to_string());
        // A delegation belongs to its parent session, not to whoever is viewing
        // it: closing only detaches this client and leaves the work running.
        if state.session_manager.delegation_session_ids().await.contains(&session_id) {
            state.connections.detach_session(&session_id.0, &epoch).await;
            let _ = responder.respond(CloseSessionResponse::new());
            return;
        }
        let _freeze = match state.connections.prompts.freeze(&session_id.0) {
            Ok(freeze) => freeze,
            Err(error) => {
                let _ = responder.respond_with_error(AcpError::new(-32602, error));
                return;
            }
        };
        if let Some(token) = state.cancellations.lock().await.get(&session_id.0) {
            token.cancel();
        }
        let lifecycle_lock = state.session_manager.turn_guard(&session_id).await;
        let _lifecycle_guard = lifecycle_lock.lock().await;
        state.connections.prompts.clear(&session_id.0);
        run_session_end_hook(&state.hooks, &session_id, "close").await;
        // Background commands and scripts belong to the session: with it gone there is nobody to
        // report to, and a command left running would go on unseen.
        state.session_manager.cancel_all_background_tasks(&session_id).await;
        if let Err(e) = state.session_manager.close_session(&session_id).await {
            tracing::warn!("Failed to close session {}: {}", session_id.0, e);
        }
        state.permissions.remove(&session_id.0).await;
        state.connections.remove_session(&session_id.0).await;
        state.connections.approvals().forget(&session_id.0);
        state.provider_overrides.lock().await.remove(&session_id.0);
        let _ = responder.respond(CloseSessionResponse::new());
    }

    /// Handles `session/list`.
    ///
    /// Three real bugs this fixes relative to the earlier implementation:
    /// 1. Every listed session's `cwd` was the process-wide
    ///    `std::env::current_dir()`, not that session's own persisted
    ///    `cwd` -- directly contradicting per-session cwd tracking (see
    ///    [`drift_core::session::SessionManager::set_session_cwd`]'s doc):
    ///    every session appeared to share one directory.
    /// 2. `updated_at` (spec doc: "ISO 8601 timestamp of last activity") was
    ///    fed `created_at` -- a value that never changes after the session
    ///    is first created, so it never actually reflected activity.
    /// 3. `req.cwd` (the spec's own working-directory filter) was silently
    ///    ignored entirely (the `_req` parameter name even flagged it as
    ///    intentionally unused).
    ///
    /// Scope when `req.cwd` is omitted: every session across every project
    /// folder on disk (`~/.drift/sessions/*/`), not just this process's own
    /// project (derived from the directory it was launched in) -- an
    /// unfiltered `session/list` is meant to surface every session a client
    /// might want to resume, and which project directory a session happens
    /// to be grouped under is an on-disk implementation detail the client
    /// shouldn't need to already know just to discover it. When `req.cwd`
    /// IS given, scope narrows back to this process's own project, filtered
    /// to sessions whose own persisted cwd matches it exactly -- a client
    /// naming a specific working directory is asking about that directory,
    /// not every project on disk.
    ///
    /// Also attaches a per-session `_meta` via `SessionInfo::meta`, kept
    /// field-for-field consistent with `session/load`/`session/resume`'s
    /// `build_session_metadata_meta` wherever the same data is derivable
    /// from disk (`createdAt`, `messageCount`, `lastUserMessageAt`,
    /// `effectiveMode`) -- a client should see the same values in a list
    /// entry as it would after actually loading that session. `tokenUsage`
    /// is deliberately NOT included here: it is genuine runtime-only state
    /// (`Session.token_usage`'s own doc: "not persisted; a restored session
    /// re-accumulates from zero"), so a session not currently in memory has
    /// no truthful value to report for it, unlike every other field here
    /// which is either persisted directly or derivable from the persisted
    /// message history.
    async fn handle_list_sessions(
        state: ServerState,
        req: ListSessionsRequest,
        responder: agent_client_protocol::Responder<ListSessionsResponse>,
        epoch: ConnectionEpoch,
    ) {
        let process_cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        // Always scan every project on disk, `cwd` filter or not: since
        // `session/new` stores a session under the project folder derived
        // from ITS OWN requested `cwd` (see `SessionManager::
        // create_session_for_cwd`'s doc), a session matching a given `cwd`
        // filter is not guaranteed to live under this serving process's own
        // launch-time project -- scoping the scan to just that one project
        // (the old behavior) would silently miss it. The `cwd` filter
        // itself is applied below, per-entry, exactly as before; only the
        // scan's scope changes here.
        let summary = req
            .meta
            .as_ref()
            .and_then(|m| m.get("cc.leafai/sessionPoll"))
            .and_then(serde_json::Value::as_bool)
            == Some(true);
        // Opt-in only. Never read transcripts for normal sidebar polling.
        let history_ids = req
            .meta
            .as_ref()
            .and_then(|m| m.get("cc.leafai/delegationHistory"))
            .and_then(|v| v.as_array())
            .filter(|_| summary)
            .map(|ids| {
                ids.iter()
                    .take(64)
                    .filter_map(|v| v.as_str())
                    .collect::<std::collections::HashSet<_>>()
            });
        let persisted = if summary {
            state.session_manager.list_session_summaries().await
        } else {
            state.session_manager.list_all_persisted_session_entries().await
        };
        let mut entries = match persisted {
            Ok(entries) => entries,
            Err(e) => {
                tracing::warn!("Failed to list persisted sessions: {}", e);
                Vec::new()
            }
        };
        let active_entries = state.session_manager.list_active_session_entries().await;
        let active_ids: std::collections::HashSet<_> =
            active_entries.iter().map(|entry| entry.metadata.id.clone()).collect();
        let persisted_ids: std::collections::HashSet<_> =
            entries.iter().map(|entry| entry.metadata.id.clone()).collect();
        entries.extend(
            active_entries.into_iter().filter(|entry| !persisted_ids.contains(&entry.metadata.id)),
        );
        let delegation_ids = state.session_manager.delegation_session_ids().await;
        let delegation_info = state.session_manager.delegations_by_sub_session().await;
        let sessions = {
            let mut infos = Vec::with_capacity(entries.len());
            for entry in entries {
                if !state.connections.permits(&entry.metadata.id, &epoch) {
                    continue;
                }
                // A session created before per-session cwd tracking
                // existed has no persisted cwd; the process cwd is the
                // same fallback `make_session_context` uses for such a
                // session's actual tool calls, so it's the least
                // surprising value to report here too.
                let session_cwd = entry
                    .metadata
                    .cwd
                    .as_deref()
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| process_cwd.clone());

                if let Some(filter_cwd) = &req.cwd
                    && &session_cwd != filter_cwd
                {
                    continue;
                }

                let updated_at = entry
                    .last_activity_at
                    .map(|ts| ts.to_rfc3339())
                    .unwrap_or_else(|| entry.metadata.created_at.clone());
                let active = active_ids.contains(&entry.metadata.id);
                if summary {
                    let mut meta = serde_json::Map::new();
                    meta.insert("active".into(), serde_json::json!(active));
                    let id = DriftSessionId(entry.metadata.id.clone());
                    if delegation_ids.contains(&id) {
                        meta.insert("delegate".into(), serde_json::json!(true));
                    }
                    // The `delegate` tool call returns as soon as the work starts,
                    // so this is the only source of the delegation's real state.
                    if let Some((parent, info)) = delegation_info.get(&id) {
                        let status = match info.status {
                            drift_core::BackgroundTaskStatus::Running => "running",
                            drift_core::BackgroundTaskStatus::Completed => "completed",
                            drift_core::BackgroundTaskStatus::Failed => "failed",
                            drift_core::BackgroundTaskStatus::Cancelled => "cancelled",
                        };
                        let prompt: String = info.prompt.chars().take(200).collect();
                        meta.insert(
                            "delegation".into(),
                            serde_json::json!({"parentSessionId": parent.0, "status": status, "prompt": prompt}),
                        );
                    }
                    if active {
                        meta.insert(
                            "running".into(),
                            serde_json::json!(
                                state.connections.prompts.has_work(&entry.metadata.id)
                            ),
                        );
                    }
                    if let Some(ids) = &history_ids {
                        if !ids.contains(entry.metadata.id.as_str()) {
                            continue;
                        }
                        let base = state
                            .session_manager
                            .persistence_base_dir()
                            .map(std::path::PathBuf::from);
                        let project = entry.metadata.project_name.clone();
                        let id = entry.metadata.id.clone();
                        let rows = tokio::task::spawn_blocking(move || {
                            Self::historical_delegations(&base?, &project, &id)
                        })
                        .await
                        .ok()
                        .flatten();
                        meta.insert("delegations".into(), serde_json::json!(rows));
                    }
                    infos.push(
                        SessionInfo::new(SessionId::from(entry.metadata.id), session_cwd)
                            .title(entry.metadata.name)
                            .updated_at(updated_at)
                            .meta(Some(meta)),
                    );
                    continue;
                }
                let effective_mode = state
                    .permissions
                    .effective_mode(&entry.metadata.id)
                    .await
                    .wire_id()
                    .to_string();
                let mut meta = serde_json::Map::new();
                meta.insert(
                    "createdAt".to_string(),
                    serde_json::Value::String(entry.metadata.created_at.clone()),
                );
                meta.insert("messageCount".to_string(), serde_json::json!(entry.message_count));
                if let Some(ts) = entry.last_user_message_at {
                    meta.insert(
                        "lastUserMessageAt".to_string(),
                        serde_json::Value::String(ts.to_rfc3339()),
                    );
                }
                meta.insert("effectiveMode".to_string(), serde_json::Value::String(effective_mode));

                let running = state
                    .cancellations
                    .lock()
                    .await
                    .get(&entry.metadata.id)
                    .is_some_and(|t| !t.is_cancelled());
                let connection_count = if active {
                    state.connections.connection_count(&entry.metadata.id).await
                } else {
                    0
                };
                meta.insert(
                    "shared".into(),
                    serde_json::json!(state.connections.shared_with(&entry.metadata.id, &epoch)),
                );
                meta.insert("active".into(), serde_json::json!(active));
                meta.insert(
                    "queueLength".into(),
                    serde_json::json!(state.connections.prompts.len(&entry.metadata.id)),
                );
                meta.insert("running".into(), serde_json::json!(running));
                meta.insert("connectionCount".into(), serde_json::json!(connection_count));

                let session_id: SessionId = entry.metadata.id.into();
                infos.push(
                    SessionInfo::new(session_id, session_cwd)
                        .title(entry.metadata.name)
                        .updated_at(updated_at)
                        .meta(Some(meta)),
                );
            }
            infos
        };
        let _ = responder.respond(ListSessionsResponse::new(sessions));
    }

    // Look up only an authorized list entry. Never resume a runtime, replay
    // session notifications or return raw tool results to the browser.
    fn historical_delegations(
        base: &std::path::Path,
        project: &str,
        id: &str,
    ) -> Option<Vec<serde_json::Value>> {
        for component in [project, id] {
            if std::path::Path::new(component).file_name()?.to_str()? != component {
                return None;
            }
        }
        let store = drift_core::SessionStore::open(base, project, id);
        let metadata = store.load_metadata().ok()?;
        if metadata.id != id || metadata.project_name != project {
            return None;
        }
        let path = store.session_dir().join("messages.json");
        if !path.try_exists().ok()? {
            return Some(vec![]);
        }
        if path.metadata().ok()?.len() > 8 * 1024 * 1024 {
            return None;
        }
        let (messages, _, _) = store.load_messages().ok()?;
        let mut calls = std::collections::BTreeMap::new();
        for message in &messages {
            let mut add = |name: String, key: String| {
                let lower = name.to_lowercase();
                if ["delegat", "spawn", "subagent"].iter().any(|s| lower.contains(s))
                    && calls.len() < 100
                {
                    calls.insert(
                        key.clone(),
                        serde_json::json!({"id": key, "title": name, "status": "unknown"}),
                    );
                }
            };
            match StoredMessage::from(message) {
                StoredMessage::ToolCall { tool_name, tool_call_id, .. } => {
                    add(tool_name, tool_call_id)
                }
                StoredMessage::ReasonedToolCall { tool_calls, .. } => {
                    for call in tool_calls {
                        add(call.tool_name, call.tool_call_id);
                    }
                }
                StoredMessage::Tool { tool_call_id, output, error, .. } => {
                    if let Some(row) = calls.get_mut(&tool_call_id) {
                        row["status"] =
                            serde_json::json!(if error.is_some() { "failed" } else { "completed" });
                        if let Some(target) =
                            ["sub_session_id", "subSessionId", "sessionId", "session_id"]
                                .iter()
                                .find_map(|key| output.get(*key).and_then(|v| v.as_str()))
                        {
                            row["targetSessionId"] = serde_json::json!(target);
                        }
                    }
                }
                _ => {}
            }
        }
        Some(calls.into_values().collect())
    }

    /// Handles `session/delete` -- permanently deletes a session known via
    /// `session/list` (per the spec: "Deletes an existing session from
    /// `session/list`"). Unlike `session/close`, which deliberately leaves
    /// a session restorable on disk, this removes it entirely: the
    /// in-memory session (if any is currently loaded) and its whole
    /// on-disk directory (metadata, messages, trajectory, plan, io log).
    ///
    /// Also clears any per-session permission overlay/mode override and
    /// cancels an in-flight turn for this session first, exactly like
    /// `session/close` does -- a session mid-turn should not be silently
    /// deleted out from under a running generation.
    async fn handle_delete_session(
        state: ServerState,
        req: DeleteSessionRequest,
        responder: agent_client_protocol::Responder<DeleteSessionResponse>,
    ) {
        let session_id = DriftSessionId(req.session_id.0.to_string());
        let _freeze = match state.connections.prompts.freeze(&session_id.0) {
            Ok(freeze) => freeze,
            Err(error) => {
                let _ = responder.respond_with_error(AcpError::new(-32602, error));
                return;
            }
        };
        if let Some(token) = state.cancellations.lock().await.get(&session_id.0) {
            token.cancel();
        }
        let lifecycle_lock = state.session_manager.turn_guard(&session_id).await;
        let _lifecycle_guard = lifecycle_lock.lock().await;
        state.connections.prompts.clear(&session_id.0);
        run_session_end_hook(&state.hooks, &session_id, "delete").await;
        if let Some(token) = state.cancellations.lock().await.get(&session_id.0) {
            token.cancel();
        }
        state.session_manager.cancel_all_background_tasks(&session_id).await;
        state.permissions.remove(&session_id.0).await;
        state.connections.remove_session(&session_id.0).await;
        state.connections.approvals().forget(&session_id.0);
        state.provider_overrides.lock().await.remove(&session_id.0);
        match state.session_manager.delete_persisted_session(&session_id).await {
            Ok(()) => {
                state.connections.share_session(&session_id.0, None, false).await;
                let _ = responder.respond(DeleteSessionResponse::new());
            }
            Err(e) => {
                let _ = responder.respond_with_error(AcpError::new(
                    -32602,
                    format!("session not found: {} ({e})", session_id.0),
                ));
            }
        }
    }

    /// Handles session/set_mode — updates drift's actual permission-mode
    /// enforcement for this session (via a `PermissionRuntime` override, see
    /// [`crate::acp_permission::PermissionRuntime::set_mode_override`]), not
    /// just a persisted label. `mode_id` must be one of the five ids
    /// [`crate::config::PermissionMode::wire_id`] produces
    /// (`enforce`/`ask`/`bypass`/`plan`/`auto_approve`) -- an unknown id is
    /// rejected with a JSON-RPC error rather than silently accepted as an
    /// inert string, since a client that got `Ok` back for a typo'd id
    /// would reasonably believe the mode actually changed.
    async fn handle_set_session_mode(
        state: ServerState,
        req: SetSessionModeRequest,
        responder: agent_client_protocol::Responder<SetSessionModeResponse>,
    ) {
        let raw_id: String = req.session_id.0.to_string();
        let mode_id = req.mode_id.0.to_string();

        let Some(mode) = crate::config::PermissionMode::from_wire_id(&mode_id) else {
            let known = crate::config::PermissionMode::ALL
                .iter()
                .map(|m| m.wire_id())
                .collect::<Vec<_>>()
                .join(", ");
            let _ = responder.respond_with_error(AcpError::new(
                -32602,
                format!("unknown permission mode '{mode_id}'; known modes: {known}"),
            ));
            return;
        };

        Self::ensure_session(&state, &raw_id).await;
        let session_id = DriftSessionId(raw_id);
        if let Err(why) = Self::apply_session_mode(&state, &session_id, mode, &mode_id).await {
            let _ = responder.respond_with_error(AcpError::new(-32602, why));
            return;
        }
        let _ = responder.respond(SetSessionModeResponse::new());
    }

    /// Applies a permission-mode switch for `session_id`: installs the
    /// in-memory override that actually changes enforcement, and persists
    /// the human-readable label to session metadata (informational only --
    /// surfaced by `session/list` and similar, doesn't itself drive any
    /// behavior, so a failure there is logged and swallowed rather than
    /// failing the caller's request).
    ///
    /// Shared by ACP `session/set_mode` ([`Self::handle_set_session_mode`])
    /// and the `/mode` slash command (`crate::slash`), so the two can never
    /// drift out of sync on what a mode switch actually does -- both are
    /// just different ways to reach the exact same two writes.
    pub(crate) async fn apply_session_mode(
        state: &ServerState,
        session_id: &DriftSessionId,
        mode: crate::config::PermissionMode,
        mode_id: &str,
    ) -> Result<(), String> {
        // Both entry points (`session/set_mode` and `/mode`) come through here, so this is the
        // one place a supervisor's mode restriction has to hold.
        if let Some(why) = Self::mode_refusal(state, mode_id) {
            tracing::warn!("Refused permission mode {mode_id} for session {}: {why}", session_id.0);
            return Err(why);
        }
        info!("Setting permission mode for session {}: {}", session_id.0, mode_id);
        state.permissions.set_mode_override(&session_id.0, mode).await;
        if let Err(e) =
            state.session_manager.set_session_mode(session_id, mode_id.to_string()).await
        {
            tracing::warn!(
                "Failed to persist permission mode label for session {}: {}",
                session_id.0,
                e
            );
        }
        Ok(())
    }

    /// Why `mode_id` may not be entered under this process's worker policy, or `None`.
    pub(crate) fn mode_refusal(state: &ServerState, mode_id: &str) -> Option<String> {
        state.config.worker_policy.as_ref()?.mode_refusal(mode_id)
    }

    /// Drift-specific `session/set_config_option` config id: replaces the
    /// session's active system prompt (the same operation `/agent:` mid-session
    /// switching performs) with the request's freeform string value. Not part
    /// of the ACP spec's own vocabulary -- `config_id` is an opaque agent-defined
    /// string -- but reuses the spec-standard `session/set_config_option`
    /// request rather than a custom extension method, so any ACP client can
    /// invoke it once it knows the id (advertised out of band, e.g. in the
    /// agent's own docs, since v1's `SessionConfigKind` has no freeform-text
    /// option shape to formally advertise it as a discoverable config option).
    const SYSTEM_PROMPT_CONFIG_ID: &str = "system_prompt";

    const THINKING_CONFIG_ID: &str = "reasoning_effort";
    const THINKING_LEVELS: &[&str] =
        &["default", "none", "on", "minimal", "low", "medium", "high", "xhigh", "max"];

    pub(crate) async fn thinking_option(
        state: &ServerState,
        session_id: &DriftSessionId,
    ) -> Option<serde_json::Value> {
        let config = match state.provider_overrides.lock().await.get(&session_id.0) {
            Some(over) => Some(over.config.clone()),
            None => state.provider_config.clone(),
        }?;
        let levels = config.thinking_levels();
        if levels.is_empty() {
            return None;
        }
        let value = state
            .session_manager
            .session_config_option(session_id, Self::THINKING_CONFIG_ID)
            .await
            .filter(|value| levels.contains(&value.as_str()))
            .unwrap_or_else(|| "default".into());
        Some(
            serde_json::json!({"id":Self::THINKING_CONFIG_ID,"name":"Thinking level","category":"thought_level","type":"select","currentValue":value,"options":levels,"providerDefault":config.reasoning_effort}),
        )
    }

    /// Handles session/set_config_option — updates a config value in persistent
    /// metadata, with one special case: `config_id: "system_prompt"` replaces
    /// the session's live active system prompt (see
    /// [`Self::SYSTEM_PROMPT_CONFIG_ID`]) instead of being stored as an opaque
    /// metadata key/value pair, since a system prompt needs to actually take
    /// effect on the next turn, not just be recorded. A blank/whitespace-only
    /// value is treated as "clear the override": the session reverts to the
    /// built-in default prompt ([`Self::build_default_system_prompt`]) rather
    /// than being left with a literal empty system message -- ACP's
    /// `SetSessionConfigOptionRequest.value` is a required, non-nullable
    /// field (a spec-compliant `null` can't reach this code at all), so an
    /// empty string is the only "no override" shape a client can actually
    /// send.
    async fn handle_set_config_option(
        state: ServerState,
        req: SetSessionConfigOptionRequest,
        responder: agent_client_protocol::Responder<SetSessionConfigOptionResponse>,
    ) {
        let raw_id: String = req.session_id.0.to_string();
        Self::ensure_session(&state, &raw_id).await;
        let session_id = DriftSessionId(raw_id);
        let config_id = req.config_id.0.to_string();
        let value = req
            .value
            .as_value_id()
            .map(ToString::to_string)
            .or_else(|| req.value.as_bool().map(|b| b.to_string()))
            .unwrap_or_default();

        if config_id == Self::THINKING_CONFIG_ID {
            let Some(option) = Self::thinking_option(&state, &session_id).await else {
                let _ = responder.respond_with_error(
                    AcpError::invalid_params()
                        .data("thinking level is not supported by the active model"),
                );
                return;
            };
            if !option["options"]
                .as_array()
                .is_some_and(|options| options.iter().any(|level| level.as_str() == Some(&value)))
            {
                let _ = responder.respond_with_error(
                    AcpError::invalid_params()
                        .data("unsupported thinking level for the active model"),
                );
                return;
            }
            if let Err(error) = state
                .session_manager
                .set_session_config_option(&session_id, &config_id, &value)
                .await
            {
                let _ = responder.respond_with_error(AcpError::new(-32603, error.to_string()));
                return;
            }
            let meta = serde_json::Map::from_iter([(
                "thinkingLevel".into(),
                Self::thinking_option(&state, &session_id).await.unwrap_or(serde_json::Value::Null),
            )]);
            let _ = responder.respond(SetSessionConfigOptionResponse::new(vec![]).meta(meta));
            return;
        }
        if config_id == Self::SYSTEM_PROMPT_CONFIG_ID {
            let effective_prompt = if value.trim().is_empty() {
                info!(
                    "Reverting session {} to the built-in system prompt (blank value)",
                    session_id.0
                );
                Self::build_default_system_prompt(&state, &session_id).await
            } else {
                info!("Switching system prompt for session {} via set_config_option", session_id.0);
                value
            };
            if let Err(e) =
                Self::switch_session_system_prompt(&state, &session_id, &effective_prompt).await
            {
                tracing::warn!(
                    "Failed to switch system prompt for session {}: {}",
                    session_id.0,
                    e
                );
            }
        } else {
            info!("Setting config option for session {}: {} = {}", session_id.0, config_id, value);
            if let Err(e) = state
                .session_manager
                .set_session_config_option(&session_id, &config_id, &value)
                .await
            {
                tracing::warn!("Failed to set config option for session {}: {}", session_id.0, e);
            }
        }
        // Return empty config list: we store arbitrary key-value pairs in metadata
        // but have no predefined config schema to populate SessionConfigOption structs.
        let _ = responder.respond(SetSessionConfigOptionResponse::new(vec![]));
    }

    /// Handles authenticate request — accepts any method (Drift runs locally, no auth needed).
    async fn handle_authenticate(
        _state: ServerState,
        _req: AuthenticateRequest,
        responder: agent_client_protocol::Responder<AuthenticateResponse>,
    ) {
        let _ = responder.respond(AuthenticateResponse::new());
    }

    /// Handles a prompt request with tool calling support.
    /// Handles a `session/cancel` notification by signalling the cancellation
    /// token for the targeted session, if a prompt turn is currently in flight.
    async fn handle_cancel(state: ServerState, cancel: CancelNotification) {
        let sid = cancel.session_id.0.to_string();
        debug!("Received cancel notification for session: {}", sid);
        if !state.connections.prompts.abort(&sid)
            && let Some(token) = state.cancellations.lock().await.get(&sid)
        {
            token.cancel();
        }
    }

    /// The same streamed text/reasoning delivery for ordinary and queued
    /// turns. Drain before admitting the next prompt.
    fn session_stream(
        state: &ServerState,
        raw_id: &str,
    ) -> (
        Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
        Option<tokio::task::JoinHandle<()>>,
    ) {
        if state.stream {
            let (sd_tx, mut sd_rx) =
                tokio::sync::mpsc::unbounded_channel::<drift_provider::StreamDelta>();
            let stream_state = state.clone();
            let stream_raw_id = raw_id.to_string();
            let handle = tokio::spawn(async move {
                // Reasoning deltas arrive token-by-token, which renders as choppy
                // text on the client. Coalesce consecutive thinking pieces into
                // one thought chunk, flushing when any of these happens first:
                //   - ~1s of quiet since the last thinking delta (a debounce that
                //     keeps a coherent thought together until the model pauses),
                //   - answer text begins (the model moved past thinking), or
                //   - the stream closes (the response — possibly tool-call-only —
                //     completed).
                // Answer text is forwarded immediately — except whitespace-only
                // deltas: some models (agnes-2.0-flash) emit nothing but
                // newlines on the text channel during tool-calling steps, with
                // all real content in reasoning — forwarding those blank
                // deltas renders as empty message bubbles on the client.
                // Whitespace is therefore buffered in `pending_ws` and flushed
                // as a prefix of the next non-whitespace delta (preserving
                // intentional formatting like paragraph breaks), or silently
                // dropped when the stream/turn ends without further real text.
                // The sink spans the whole turn (several generations), so this
                // buffering also swallows the blank text of later tool-call-
                // only generations, not just a leading one.
                let mut thinking = String::new();
                let mut pending_ws = String::new();
                // Deadline pushed forward on every thinking delta, so it fires ~1s
                // after the model stops emitting reasoning rather than mid-thought.
                let mut flush_deadline: Option<tokio::time::Instant> = None;

                // Broadcasts to every connection currently attached to this
                // session, not just the one that started this turn -- see
                // `broadcast_session_update`'s doc. Per-connection send
                // failures are logged there and don't stop the stream: with
                // more than one attached client, one going away is not a
                // reason to stop delivering to the others.
                async fn send_thought(state: &ServerState, raw_id: &str, text: String) {
                    broadcast_session_update(
                        state,
                        raw_id,
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            create_text_content_block(text),
                        )),
                    )
                    .await;
                }

                loop {
                    let delta = match flush_deadline {
                        Some(deadline) => tokio::select! {
                            biased;
                            d = sd_rx.recv() => d,
                            _ = tokio::time::sleep_until(deadline) => {
                                send_thought(
                                    &stream_state,
                                    &stream_raw_id,
                                    std::mem::take(&mut thinking),
                                )
                                .await;
                                flush_deadline = None;
                                continue;
                            }
                        },
                        None => sd_rx.recv().await,
                    };

                    match delta {
                        Some(drift_provider::StreamDelta::Activity) => continue,
                        Some(drift_provider::StreamDelta::Reasoning(r)) => {
                            thinking.push_str(&r);
                            // Reset the debounce: flush only once the model goes
                            // quiet for ~1s, keeping a single thought intact.
                            flush_deadline = Some(
                                tokio::time::Instant::now() + std::time::Duration::from_secs(1),
                            );
                        }
                        Some(drift_provider::StreamDelta::Text(t)) => {
                            // Whitespace-only text: hold it back (don't flush
                            // thinking, don't emit a bubble). It is prepended to
                            // the next real delta so intentional formatting
                            // (paragraph breaks) survives, and silently dropped
                            // if none ever arrives.
                            if t.trim().is_empty() {
                                pending_ws.push_str(&t);
                                continue;
                            }
                            // Real answer text is starting: flush pending thinking
                            // first so it renders as a complete block before it.
                            if !thinking.is_empty() {
                                send_thought(
                                    &stream_state,
                                    &stream_raw_id,
                                    std::mem::take(&mut thinking),
                                )
                                .await;
                            }
                            flush_deadline = None;
                            let payload = format!("{}{t}", std::mem::take(&mut pending_ws));
                            broadcast_session_update(
                                &stream_state,
                                &stream_raw_id,
                                SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                    create_text_content_block(payload),
                                )),
                            )
                            .await;
                        }
                        None => {
                            // Stream closed: flush any trailing thinking.
                            if !thinking.is_empty() {
                                send_thought(
                                    &stream_state,
                                    &stream_raw_id,
                                    std::mem::take(&mut thinking),
                                )
                                .await;
                            }
                            break;
                        }
                    }
                }
            });
            (Some(sd_tx), Some(handle))
        } else {
            (None, None)
        }
    }

    /// Opt-in progress for browser requests. Unicast correlation metadata
    /// never changes the standard ACP prompt response or other clients' wire.
    fn queue_progress(
        connection: &ConnectionTo<Client>,
        req: &PromptRequest,
        status: &str,
        request_id: Option<&str>,
    ) {
        let Some(client_id) = req
            .meta
            .as_ref()
            .and_then(|m| m.get("cc.leafai/queueRequest"))
            .and_then(serde_json::Value::as_str)
            .filter(|v| !v.is_empty() && v.len() <= 128)
        else {
            return;
        };
        if let Ok(notification) = agent_client_protocol::UntypedMessage::new(
            SESSION_QUEUE_PROGRESS,
            serde_json::json!({"sessionId":req.session_id.0,"client_id":client_id,"request_id":request_id,"status":status}),
        ) {
            let _ = connection.send_notification(notification);
        }
    }

    fn handle_promote(state: &ServerState, message: Dispatch, epoch: &ConnectionEpoch) {
        let Dispatch::Request(request, responder) = message else { return };
        let result = (|| {
            let id = request
                .params
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(AcpError::invalid_params)?;
            let request_id = request
                .params
                .get("request_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(AcpError::invalid_params)?;
            if epoch.is_peer() || !state.connections.permits(id, epoch) {
                return Err(AcpError::new(-32602, "session not found or not accessible"));
            }
            let promoted = state.connections.prompts.promote(id, request_id);
            Ok(serde_json::json!({"promoted":promoted,"request_id":request_id}))
        })();
        let _ = responder.respond_with_result(result);
    }

    fn handle_dequeue(state: &ServerState, message: Dispatch, epoch: &ConnectionEpoch) {
        let Dispatch::Request(request, responder) = message else { return };
        let result = (|| {
            let id = request
                .params
                .get("sessionId")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(AcpError::invalid_params)?;
            let request_id = request
                .params
                .get("request_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(AcpError::invalid_params)?;
            if epoch.is_peer() || !state.connections.permits(id, epoch) {
                return Err(AcpError::new(-32602, "session not found or not accessible"));
            }
            let removed = state.connections.prompts.remove(id, request_id);
            Ok(serde_json::json!({"removed":removed,"request_id":request_id}))
        })();
        let _ = responder.respond_with_result(result);
    }

    async fn admit_prompt(
        state: &ServerState,
        req: &PromptRequest,
        epoch: &ConnectionEpoch,
    ) -> Result<Option<crate::prompt_queue::Ticket>, AcpError> {
        let id = req.session_id.0.as_ref();
        let depth = crate::agent_conn::depth_from_meta(req.meta.as_ref());
        if depth > 0 {
            state.connections.enter_peer_mode(epoch).await;
        }
        if !state.connections.permits(id, epoch)
            || (epoch.is_peer() && !Self::session_loadable(state, id).await)
        {
            return Err(AcpError::new(-32602, "session not found or not accessible"));
        }
        validate_attachments(&req.prompt).map_err(|e| AcpError::invalid_params().data(e))?;
        let attached = has_attachments(&req.prompt);
        let raw_text = extract_text_from_prompt(&req.prompt);
        let priority = req
            .meta
            .as_ref()
            .and_then(|m| m.get("cc.leafai/insert"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if priority {
            if epoch.is_peer() {
                return Err(AcpError::new(
                    -32602,
                    "priority insertion is reserved for direct users",
                ));
            }
            if (raw_text.trim().is_empty() && !attached) || raw_text.len() > 256 * 1024 {
                return Err(AcpError::new(
                    -32602,
                    "inserted prompt must be nonempty and at most 256 KiB",
                ));
            }
            if !Self::session_loadable(state, id).await {
                return Err(AcpError::new(-32602, "session not found or not accessible"));
            }
            return state
                .connections
                .prompts
                .insert(id, "client-insert")
                .map(Some)
                .map_err(|e| AcpError::new(-32602, e));
        }
        let management = !attached
            && crate::plugin_invoke::parse(&raw_text).is_none()
            && crate::slash::parse_slash(&raw_text).is_some();
        if management {
            return Ok(None);
        }
        state
            .connections
            .prompts
            .enqueue(id, if epoch.is_peer() { "peer" } else { "client" })
            .map(Some)
            .map_err(|e| AcpError::new(-32602, e))
    }

    async fn handle_prompt_request(
        state: ServerState,
        req: PromptRequest,
        responder: agent_client_protocol::Responder<PromptResponse>,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
        ticket: Option<crate::prompt_queue::Ticket>,
        expiry: Option<drift_core::agent_link::AuthorizationExpiry>,
    ) {
        let raw_id: String = req.session_id.0.to_string();
        debug!("Received prompt request for session: {}", raw_id);

        let session_id = DriftSessionId(raw_id.clone());
        let depth = crate::agent_conn::depth_from_meta(req.meta.as_ref());
        let management = ticket.is_none();
        let _turn_guard = if let Some(ticket) = ticket {
            let lock = state.session_manager.turn_guard(&session_id).await;
            let admission = async {
                if let Some(revoked) = expiry.clone() {
                    tokio::select! {
                        biased;
                        _ = revoked => None,
                        guard = ticket.begin(lock) => guard,
                    }
                } else {
                    ticket.begin(lock).await
                }
            };
            let Some(guard) = admission.await else {
                let _ = responder.respond(PromptResponse::new(StopReason::Cancelled));
                return;
            };
            Some(guard)
        } else {
            None
        };
        if !state.connections.permits(&raw_id, &epoch) {
            let _ = responder
                .respond_with_error(AcpError::new(-32602, "session not found or not accessible"));
            return;
        }
        // A logout must still stop a turn after its original socket has gone.
        // Target this guard's token only, never a later turn on the same session.
        let _revocation = expiry.zip(_turn_guard.as_ref()).map(|(revoked, guard)| {
            let token = guard.token();
            let watcher = tokio::spawn(async move {
                revoked.await;
                token.cancel();
            });
            AbortOnDrop(vec![watcher.abort_handle()])
        });
        let depth = if epoch.is_peer() { depth.max(1) } else { depth };
        let _brother_depth =
            (!management).then(|| crate::agent_conn::BrotherDepthGuard::enter(&raw_id, depth));

        // Remember this connection for the session so a background task
        // started outside this handler's scope (schedule_wakeup's deferred
        // re-prompt) can still reach the client once it fires. Tagged with
        // this connection's epoch so `acp_ws` can remove exactly its own
        // entries once the WebSocket connection closes, without disturbing
        // one a newer connection may have since inserted for the same
        // session id (see [`ConnectionRegistry`]'s doc comment).
        if !state.connections.insert(raw_id.clone(), epoch.clone(), connection.clone()).await {
            let _ = responder
                .respond_with_error(AcpError::new(-32602, "session not found or not accessible"));
            return;
        }
        let sender_epoch = epoch.clone();

        Self::queue_progress(&connection, &req, "started", None);

        // Wire up the session-scope memory path unconditionally, before the
        // session-exists branch below: `MemoryBinding`'s session-scope
        // manager starts with no storage path configured (see its doc
        // comment) and only `new_session` sets one. `handle_new_session`
        // (ACP `session/new`) and the create-fresh branch of `ensure_session`
        // both call it, but this handler -- the actual `session/prompt` entry
        // point every real turn goes through, including a session that was
        // already restored/created earlier in this same connection's
        // lifetime -- previously never did, on any of its three branches
        // (restore, create-fresh, or already-in-memory). `memory_add(scope:
        // "session")` therefore always failed with "No storage path
        // configured" for a real prompt turn, even though the same call
        // under `scope: "user"` succeeded (that scope's path is set at
        // `MemoryBinding::new()` and never depends on this hook). Setting it
        // here, unconditionally and idempotently, before any branch runs
        // closes that gap for every path through this handler.
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        state.memory.new_session(&cwd, &raw_id).await;

        // Restore existing session from disk, or create new one. A session another request
        // restored a moment ago is "already loaded", not "missing": see `ensure_session`.
        let outcome = state.session_manager.load_session(&session_id).await;
        if outcome != drift_core::LoadOutcome::AlreadyLoaded {
            if outcome == drift_core::LoadOutcome::NotFound {
                // No persisted session — create fresh
                if let Some(workflow) = state.workflow_definition.clone() {
                    state
                        .session_manager
                        .create_session_with_id_and_workflow(
                            &raw_id,
                            "ACP Session".to_string(),
                            workflow,
                        )
                        .await;
                } else {
                    state
                        .session_manager
                        .create_session_with_id(&raw_id, "ACP Session".to_string())
                        .await;
                }
                // Inject the active agent's system prompt for both branches.
                // Tool documentation is synced to the provider lazily, at
                // the first actual generation call (see `call_provider`'s
                // doc), NOT here via a standalone `provider.lock().await`:
                // this whole branch runs unconditionally before this
                // request is even known to be a slash command (the
                // interception below hasn't run yet), so locking the
                // provider here would make e.g. `/delegate` contend for the
                // same mutex an already-running turn holds locked for its
                // entire LLM HTTP round-trip -- visibly stalling a command
                // that was never going to touch the provider at all.
                let layout = session_project_layout(&state, &session_id).await;
                let full = format!("{}\n\n{layout}", state.base_system_prompt());
                state
                    .session_manager
                    .add_message(&session_id, Message::System(full.as_str().into()))
                    .await
                    .ok();
            } else {
                // Restored from disk: a turn that crashed before its
                // end-of-turn `save_messages` call can leave `messages.json`
                // with no system message at all (see `ensure_system_message`
                // for the full explanation and why this matters especially
                // for Anthropic's OAuth-bearer path). Repair it here too, not
                // just on the `session/resume` path, since a client may send
                // `session/prompt` directly against a session ID it never
                // explicitly resumed.
                Self::ensure_system_message(&state, &session_id).await;
            }
        } else {
            // Already in memory — e.g. an earlier `session/resume` on this
            // same connection already restored it, possibly without a system
            // message. Idempotent no-op if one is already present.
            Self::ensure_system_message(&state, &session_id).await;
        }

        // Route tracing for this turn into the session's own drift.log so logs
        // never reach stderr (part of the ACP stdio channel).
        crate::log_writer::set_session_log(
            state.session_manager.session_log_path(&session_id).await,
        );

        // Intercept `/skill:<plugin>:<skill>`, `/cmd:<plugin>:<command>`, and
        // `/agent:<plugin>:<agent>` BEFORE the built-in slash-command parser
        // below: `plugin_invoke::parse` only recognizes those three exact
        // prefixes and returns `None` for anything else (including plain
        // `/skill` with no plugin, which `parse_slash` doesn't otherwise
        // claim either), so checking it first cannot shadow any built-in
        // command. The reverse order would be wrong: `parse_slash`'s
        // catch-all `other => Unknown command: /{other}` arm matches
        // *everything* starting with `/`, so it would swallow
        // `/skill:demo:greet` as an "unknown command" before this branch
        // ever ran.
        //
        // Unlike the built-in slash commands below, these do NOT
        // short-circuit the turn on success: resolution failure ends the
        // turn with an error reply (matching a slash-command usage error),
        // but success rewrites the effective prompt text and falls through
        // into the normal turn flow, so the model actually runs against the
        // resolved skill/command/agent content. `/agent` additionally
        // replaces the session's active system message before falling
        // through (or, with no `description`, ends the turn immediately
        // after switching — there is nothing to run yet).
        let raw_prompt_text = extract_text_from_prompt(&req.prompt);
        let literal_insert = req
            .meta
            .as_ref()
            .and_then(|m| m.get("cc.leafai/insert"))
            .and_then(serde_json::Value::as_bool)
            == Some(true)
            || has_attachments(&req.prompt);
        // Client-attached media (e.g. a pasted screenshot): collected once,
        // up front, and carried through to the real user message below
        // regardless of which text-resolution branch (plain prompt vs.
        // `/skill:`/`/cmd:`/`/agent:`) ends up supplying the final prompt
        // text — an attached image is part of the turn's input either way,
        // not tied to which text path produced the accompanying words.
        let prompt_media = extract_media_from_prompt(&req.prompt);
        let mut plugin_prompt_override: Option<String> = None;
        if !literal_insert && let Some(parsed) = crate::plugin_invoke::parse(&raw_prompt_text) {
            match parsed.and_then(|inv| crate::plugin_invoke::resolve(&inv)) {
                Ok(crate::plugin_invoke::PluginResolution::Prompt(text)) => {
                    plugin_prompt_override = Some(text);
                }
                Ok(crate::plugin_invoke::PluginResolution::List(listing)) => {
                    broadcast_session_update(
                        &state,
                        &raw_id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            create_text_content_block(listing),
                        )),
                    )
                    .await;
                    let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                    return;
                }
                Ok(crate::plugin_invoke::PluginResolution::AgentSwitch {
                    system_prompt,
                    continuation,
                }) => {
                    if let Err(e) =
                        Self::switch_session_system_prompt(&state, &session_id, &system_prompt)
                            .await
                    {
                        tracing::warn!(
                            "Failed to switch system prompt for session {}: {}",
                            session_id.0,
                            e
                        );
                    }
                    match continuation {
                        Some(text) => plugin_prompt_override = Some(text),
                        None => {
                            broadcast_session_update(
                                &state,
                                &raw_id,
                                SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                    create_text_content_block(
                                        "Switched this session's active agent.".to_string(),
                                    ),
                                )),
                            )
                            .await;
                            let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                            return;
                        }
                    }
                }
                Err(usage_or_error) => {
                    broadcast_session_update(
                        &state,
                        &raw_id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            create_text_content_block(usage_or_error),
                        )),
                    )
                    .await;
                    let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                    return;
                }
            }
        }

        // Intercept built-in slash commands before this counts as a real
        // turn: no user message is added and the LLM loop is skipped. Only
        // reached when the text was NOT a `/skill:`/`/cmd:`/`/agent:`
        // invocation above (`plugin_prompt_override` would already carry a
        // resolved prompt otherwise, and re-parsing *that* resolved text as
        // a slash command here would be wrong — a skill/command body that
        // happens to start with `/` is prompt content, not a command). The
        // session already exists (restore/create above) so /recent works on
        // a resumed session.
        if !literal_insert
            && plugin_prompt_override.is_none()
            && let Some(parsed) = crate::slash::parse_slash(&raw_prompt_text)
        {
            let peer_command = raw_prompt_text.split_whitespace().next() == Some("/peer");
            let reply = match parsed {
                Ok(crate::slash::SlashCommand::Insert { .. }) if epoch.is_peer() => {
                    "Priority insertion is reserved for direct users.".to_string()
                }
                Ok(crate::slash::SlashCommand::Prompt { .. }) if epoch.is_peer() => {
                    "Local session prompt command is only available to direct users.".to_string()
                }
                Ok(crate::slash::SlashCommand::Peer(_)) if epoch.is_peer() => {
                    "Peer management slash commands are only available to direct users.".to_string()
                }
                Ok(crate::slash::SlashCommand::Peer(cmd)) => {
                    let prompter = crate::acp_permission::AcpUserPrompter::new(
                        raw_id.clone(),
                        state.connections.approvals().clone(),
                    );
                    crate::peer_slash::render(
                        crate::peer_slash::execute_local(
                            &state,
                            &raw_id,
                            epoch.owner(),
                            cmd,
                            Some(&prompter),
                        )
                        .await,
                        true,
                    )
                }
                Ok(cmd) => {
                    crate::slash::dispatch(
                        &state,
                        &session_id,
                        cmd,
                        &None,
                        crate::slash::SlashOutputFormat::Acp,
                    )
                    .await
                }
                Err(usage) => usage,
            };
            let update = SessionUpdate::AgentMessageChunk(ContentChunk::new(
                create_text_content_block(reply),
            ));
            if peer_command {
                let _ = connection
                    .send_notification(SessionNotification::new(req.session_id.clone(), update));
            } else {
                broadcast_session_update(&state, &raw_id, update).await;
            }
            let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
            return;
        }

        // Intercept `!<command>` shell escapes, mirroring chat mode's own
        // handling (`chat::run_shell_escape`) but adapted for a transport
        // with no terminal to inherit stdio from: the child's stdout/stderr
        // are captured and streamed back as session updates instead. Like
        // the slash-command branch above, this bypasses the LLM/tool loop
        // and the permission system entirely -- a human typing `!rm -rf x`
        // over their own connection is not a model-issued tool call, so no
        // `shell_exec` permission check applies. Only reached when the text
        // was not already resolved by the plugin-invocation branch above,
        // for the same reason slash commands aren't re-parsed there either:
        // a resolved skill/command body starting with `!` is prompt
        // content, not a live shell escape.
        if !literal_insert
            && plugin_prompt_override.is_none()
            && let Some(command) = crate::shell_escape::parse_shell_escape(&raw_prompt_text)
        {
            // A supervisor that forbids the escape must be asked before ANY other handling:
            // this path skips the permission system by design, so it is refused outright.
            if state.config.worker_policy.as_ref().is_some_and(|p| p.disable_shell_escape) {
                broadcast_session_update(
                    &state,
                    &raw_id,
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(create_text_content_block(
                        "The `!` shell escape is disabled by the policy this agent runs under."
                            .to_string(),
                    ))),
                )
                .await;
                let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                return;
            }
            if command.is_empty() {
                broadcast_session_update(
                    &state,
                    &raw_id,
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(create_text_content_block(
                        "Usage: !<command>".to_string(),
                    ))),
                )
                .await;
                let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                return;
            }

            // The session queue has already granted exclusive turn admission.
            let cancel_token = _turn_guard.as_ref().expect("execution has a turn guard").token();
            state.cancellations.lock().await.insert(session_id.0.clone(), cancel_token.clone());

            crate::shell_escape::run_shell_escape_acp(
                &state,
                &session_id,
                &raw_id,
                command,
                &cancel_token,
            )
            .await;

            remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token).await;
            let stop_reason = if cancel_token.is_cancelled() {
                StopReason::Cancelled
            } else {
                StopReason::EndTurn
            };
            let _ = responder.respond(PromptResponse::new(stop_reason));
            return;
        }

        // Shared by the permission prompter built later; also handed to
        // `execute_special_tool` for the model-invocable `ask_user` tool.
        //
        // Note: a restored session may carry unclosed plan items from a
        // previous run; they are deliberately left open with no interactive
        // "continue or clear?" prompt on resume -- `/plan` lists open items
        // on request, and clearing is a manual action (a `plan` tool call
        // with `op: "close"`, or restarting the session).
        let user_prompter: Option<Arc<dyn drift_tools::UserPrompter>> =
            Some(Arc::new(crate::acp_permission::AcpUserPrompter::new(
                raw_id.clone(),
                state.connections.approvals().clone(),
            )));

        // A resolved `/skill:`/`/cmd:`/`/agent:<...> <description>` invocation
        // replaces the effective prompt text with its resolved content; a
        // plain prompt (or a failed/absent invocation, already handled above)
        // uses the raw text as before.
        let mut user_text = plugin_prompt_override.unwrap_or(raw_prompt_text);
        let attachments = attachment_text(&req.prompt);
        if !attachments.is_empty() {
            if !user_text.is_empty() {
                user_text.push_str("\n\n");
            }
            user_text.push_str(&attachments);
        }

        // UserPromptSubmit hooks: run before the prompt becomes part of the
        // conversation. A `deny` decision blocks the turn from ever starting,
        // ending it immediately with the hook's reason as the reply (mirrors
        // a slash-command usage error above -- no LLM call, no history
        // mutation). `additional_context` is folded into the prompt text on
        // success, so hooks can inject context without a tool call.
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let user_text =
            match run_user_prompt_submit_hook(&state.hooks, &session_id, &cwd, &user_text).await {
                Ok(text) => text,
                Err(reason) => {
                    broadcast_session_update(
                        &state,
                        &raw_id,
                        SessionUpdate::AgentMessageChunk(ContentChunk::new(
                            create_text_content_block(reason),
                        )),
                    )
                    .await;
                    let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
                    return;
                }
            };

        // Set up ACP session context so scripts can use acp.send() / acp.receive()
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        state.acp_binding.set_session_context(tx, user_text.clone()).await;

        // Spawn a task that forwards outbox messages as SessionNotifications
        // to every connection currently attached to this session (not just
        // the one that issued this `session/prompt`) -- see
        // `broadcast_session_update`'s doc for why.
        let notify_state = state.clone();
        let notify_raw_id = raw_id.clone();
        let notify_handle = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                let chunk = ContentChunk::new(create_text_content_block(msg));
                broadcast_session_update(
                    &notify_state,
                    &notify_raw_id,
                    SessionUpdate::AgentMessageChunk(chunk),
                )
                .await;
            }
        });

        // Optional streaming sink: forwards provider deltas to every
        // connection attached to this session as typed session updates (not
        // just the one that issued this `session/prompt` -- see
        // `broadcast_session_update`'s doc). Only created when --stream is on.
        let (stream_sink, stream_handle) = Self::session_stream(&state, &raw_id);

        // Usage update forwarder — always created (not gated on --stream) so
        // per-turn token usage is reported regardless of streaming mode.
        // Broadcasts to every connection attached to this session, not just
        // the one that started this turn -- see `broadcast_session_update`'s
        // doc. Callers hand this a fully-built `SessionNotification` (its
        // `update` and `session_id` are reused for the rebuilt per-connection
        // notifications `broadcast_session_update` sends).
        let (usage_tx, mut usage_rx) =
            tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
        let usage_state = state.clone();
        let usage_raw_id = raw_id.clone();
        let usage_handle = tokio::spawn(async move {
            while let Some(notification) = usage_rx.recv().await {
                broadcast_session_update(&usage_state, &usage_raw_id, notification.update).await;
            }
        });

        // Only the executing turn owns the cancellation token. Pending
        // requests cannot replace it or interrupt the current execution.
        let cancel_token = _turn_guard.as_ref().expect("execution has a turn guard").token();
        state.cancellations.lock().await.insert(session_id.0.clone(), cancel_token.clone());

        let user_message = if prompt_media.is_empty() {
            Message::User(user_text.clone().into())
        } else {
            Message::User(aisdk::core::messages::UserMessage::with_media(
                user_text.clone(),
                prompt_media.clone(),
            ))
        };
        if let Err(e) = state.session_manager.add_message(&session_id, user_message).await {
            tracing::warn!("Failed to add message for session {}: {}", session_id.0, e);
        }
        // The sender shows its own prompt, so it has everything up to here. The others are not
        // told the prompt; they get it from the history if they have to catch up.
        if let Some(cursor) = state.session_manager.history_end(&session_id).await {
            state.connections.checkpoint(&raw_id, Some(&sender_epoch), cursor).await;
        }

        // Record user trajectory event
        if let Err(e) = state
            .session_manager
            .record_event(
                &session_id,
                TrajectoryEvent::User {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    content: user_text,
                },
            )
            .await
        {
            tracing::warn!("Failed to record user event for session {}: {}", session_id.0, e);
        }

        let effective_permission_mode = state.permissions.effective_mode(&raw_id).await;
        let prompter: Option<Arc<dyn drift_tools::PermissionPrompter>> =
            if effective_permission_mode.wants_interactive_prompter() {
                Some(Self::build_permission_prompter(
                    effective_permission_mode,
                    raw_id.clone(),
                    state.connections.approvals().clone(),
                ))
            } else {
                None
            };

        // Run the turn, racing it against cancellation. A `None` result means
        // the client cancelled before the turn finished; dropping the in-flight
        // future aborts the provider call and releases its locks.
        let turn = async {
            match state.session_manager.session_brief(&session_id).await {
                Ok(session) => {
                    if let Some(workflow) = session.workflow {
                        Self::run_workflow(
                            state.clone(),
                            &session_id.0,
                            &workflow,
                            prompter.clone(),
                        )
                        .await
                    } else {
                        Self::run_tool_calling_loop(
                            state.clone(),
                            &session_id,
                            stream_sink.clone(),
                            Some(usage_tx),
                            prompter.clone(),
                            user_prompter.clone(),
                        )
                        .await
                    }
                }
                Err(e) => Err(AcpServerError::CoreError(e)),
            }
        };

        // Catch panics at the turn boundary. Connection-scoped handlers share
        // the JSON-RPC dispatch loop. Tool `execute` panics are already contained by
        // `execute_tool_calls`' spawn_blocking; this guards everything else in
        // the turn (provider bridge, session machinery, workflow steps).
        let turn = {
            use futures::FutureExt;
            std::panic::AssertUnwindSafe(turn).catch_unwind()
        };
        let result = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => None,
            r = turn => Some(r.unwrap_or_else(|payload| {
                Err(AcpServerError::Internal(format!(
                    "turn panicked: {}",
                    panic_message(payload.as_ref())
                )))
            })),
        };

        // Keep the turn guard through stream drainage, persistence and response.
        remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token).await;

        drop(stream_sink);
        // Drain the streaming forwarder before the final PromptResponse is
        // enqueued, so trailing chunks can't be ordered after end-of-turn.
        if let Some(handle) = stream_handle {
            let _ = handle.await;
        }

        // Clean up session context — drops the sender so notify task exits
        state.acp_binding.clear_session_context().await;
        // Wait for any pending outbox messages to flush
        let _ = notify_handle.await;
        // usage_tx was moved into run_tool_calling_loop (or dropped at the match
        // arm for the workflow/error paths), so the usage channel is already
        // closed here; await lets the forwarder drain and exit.
        let _ = usage_handle.await;

        // Save messages to disk after each turn for session resume
        if let Err(e) = state.session_manager.save_messages(&session_id).await {
            tracing::warn!("Failed to save messages for session {}: {}", session_id.0, e);
        }

        // Everything streamed has been delivered (the forwarders above are drained). Said only
        // after the text the arms below still send.
        let turn_end = async {
            if let Some(cursor) = state.session_manager.history_end(&session_id).await {
                state.connections.checkpoint(&raw_id, None, cursor).await;
            }
        };
        match result {
            None => {
                info!("Prompt turn for session {} cancelled by client", session_id.0);
                turn_end.await;
                let _ = responder.respond(PromptResponse::new(StopReason::Cancelled));
            }
            Some(Ok(final_response)) => {
                if !state.stream {
                    let chunk = ContentChunk::new(create_text_content_block(final_response));
                    broadcast_session_update(
                        &state,
                        &raw_id,
                        SessionUpdate::AgentMessageChunk(chunk),
                    )
                    .await;
                }
                turn_end.await;

                let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
            }
            Some(Err(e)) => {
                error!("Error handling prompt: {}", e);
                // Surface the concrete error as an agent message too, not just
                // in the JSON-RPC error response: clients that render prompt
                // errors generically (or not at all) would otherwise show the
                // user a bare "turn failed" with no cause. The turn still ends
                // with the error response below; the user decides what to do
                // next.
                broadcast_session_update(
                    &state,
                    &raw_id,
                    SessionUpdate::AgentMessageChunk(ContentChunk::new(create_text_content_block(
                        format!("Error: {e}"),
                    ))),
                )
                .await;
                turn_end.await;
                if let Err(rec_err) = state
                    .session_manager
                    .record_event(
                        &session_id,
                        TrajectoryEvent::Error {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            message: e.to_string(),
                        },
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to record error event for session {}: {}",
                        session_id.0,
                        rec_err
                    );
                }
                let _ = responder.respond_with_error(AcpError::new(
                    -32603,
                    format!("Failed to generate response: {}", e),
                ));
            }
        }
    }

    /// Runs the tool calling loop until completion.
    pub(crate) async fn run_tool_calling_loop(
        state: ServerState,
        session_id: &DriftSessionId,
        stream_sink: Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
        usage_sink: Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
        prompter: Option<Arc<dyn drift_tools::PermissionPrompter>>,
        user_prompter: Option<Arc<dyn drift_tools::UserPrompter>>,
    ) -> AcpServerResult<String> {
        // No iteration cap: as an ACP server, drift drives the tool loop until
        // the model stops requesting work. When a turn makes no tool calls,
        // the turn normally ends — unless the session opted into a `/nudge`,
        // in which case drift sends the configured prompt and re-queries for
        // as long as the nudge condition holds (e.g. the plan has open items).
        // Consecutive generation timeouts. Reset on any completed generation.
        // Caps the retry-on-timeout loop so a persistently slow/stuck provider
        // can't spin forever when the plan still has open items.
        let mut diagnostics = crate::loop_diagnostics::LoopDiagnostics::new(&session_id.0);
        // Watches for the model going round in circles (identical calls,
        // edits to one file that keep failing); its notice rides on the last
        // tool result of the batch that crossed the line.
        let mut stall = crate::stall_detector::StallDetector::new();
        let mut consecutive_timeouts: u32 = 0;
        const MAX_CONSECUTIVE_TIMEOUTS: u32 = 3;
        // Consecutive HTTP 429 rejections, reset by any completed generation.
        // Drives the exponential backoff of the opt-in `{429}` nudge.
        let mut consecutive_rate_limits: u32 = 0;
        // Consecutive transient provider failures (5xx/408/409, and the
        // bodyless mid-stream 400 some providers emit), reset by any
        // completed generation. Unlike 429 these are retried automatically
        // with no configuration: the request is unchanged and a retry
        // normally just works. Bounded so a persistently failing provider
        // still surfaces its error rather than spinning forever.
        let mut consecutive_transients: u32 = 0;
        const MAX_TRANSIENT_RETRIES: u32 = 3;
        // Consecutive responses that hit the output token limit with nothing
        // usable, reset by any completed generation.
        let mut consecutive_output_limits: u32 = 0;
        const MAX_OUTPUT_LIMIT_RETRIES: u32 = 2;
        // Opt-in (`/nudge plan-not-empty-once`) one-shot plan continuation:
        // disabled unless the user explicitly configures it. When enabled,
        // fires at most once per turn so a model genuinely waiting on the
        // user (e.g. a confirmation) is asked to say so explicitly instead of
        // being silently re-queried forever. Reset by any turn that actually
        // makes tool calls.
        let mut default_plan_continuation_used = false;
        // Spill policy for oversized tool results: computed once per turn, the
        // session's outputs dir is stable for the turn's lifetime.
        let spill = ToolResultSpill::for_session(&state, session_id).await;
        let generation_budget = Self::effective_max_generations_per_turn(&state, session_id).await;
        loop {
            if let Some(limit) = generation_budget
                && diagnostics.counts.generation_iterations >= u64::from(limit)
            {
                tracing::warn!(
                    session = %session_id.0,
                    limit,
                    "turn paused: per-turn model-call budget reached"
                );
                return Ok(generation_budget_message(limit));
            }
            diagnostics.counts.generation_iterations += 1;
            // Opt-in per-request window (`/nudge plan-not-empty:<sec>`): while
            // the plan has open items, a generation with no text/reasoning progress within
            // the window is cancelled. Progress resets the timer; three consecutive silent
            // attempts stop the loop. This inactivity window takes precedence over the
            // ordinary total-generation timeout.
            let nudge_window = match state
                .session_manager
                .get_nudge(session_id, drift_core::NudgeCondition::PlanNotEmpty)
                .await
            {
                Some(drift_core::NudgeConfig { timeout_secs: Some(secs), prompt, .. })
                    if state.session_manager.has_open_plan_items(session_id).await =>
                {
                    Some((Duration::from_secs(secs), prompt))
                }
                _ => None,
            };
            // A `session/cancel` is handled by the outer select in
            // `handle_prompt_request` and aborts the whole turn — that's a user
            // cancel. Here we handle the *other* kind of interruption: a single
            // generation exceeding `turn_timeout`. A timeout is recoverable —
            // if the plan still has open items we re-query to keep working;
            // only a user cancel stops a turn with work remaining.
            let result = if let Some((window, prompt)) = nudge_window {
                match crate::generation_watch::until_idle(
                    window,
                    stream_sink.as_ref(),
                    |progress| {
                        Self::generate_with_compaction_progress(
                            &state,
                            session_id,
                            progress,
                            &usage_sink,
                        )
                    },
                )
                .await
                {
                    Some(result) => {
                        consecutive_timeouts = 0;
                        result
                    }
                    None => {
                        diagnostics.counts.inactivity_timeouts += 1;
                        consecutive_timeouts += 1;
                        if consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS {
                            return Ok(format!(
                                "(Response generation stopped after {MAX_CONSECUTIVE_TIMEOUTS} consecutive inactivity timeouts; plan items remain open.)"
                            ));
                        }
                        tokio::time::sleep(transient_backoff(consecutive_timeouts)).await;
                        tracing::warn!(
                            "LLM generation for session {} produced no response within {:?}; \
                             cancelling it after inactivity and re-prompting with the plan-not-empty nudge",
                            session_id.0,
                            window
                        );
                        state
                            .session_manager
                            .add_message(session_id, Message::User(prompt.into()))
                            .await?;
                        diagnostics.counts.nudge_continuations += 1;
                        continue; // re-query the LLM with the nudge prompt
                    }
                }
            } else {
                match state.turn_timeout {
                    Some(dur) => {
                        match tokio::time::timeout(
                            dur,
                            Self::generate_with_compaction(
                                &state,
                                session_id,
                                &stream_sink,
                                &usage_sink,
                            ),
                        )
                        .await
                        {
                            Ok(result) => {
                                consecutive_timeouts = 0;
                                result
                            }
                            Err(_) => {
                                diagnostics.counts.inactivity_timeouts += 1;
                                consecutive_timeouts += 1;
                                let has_open =
                                    state.session_manager.has_open_plan_items(session_id).await;
                                tracing::warn!(
                                    "LLM generation for session {} timed out after {:?} \
                                 ({}/{} consecutive); open_plan_items={}",
                                    session_id.0,
                                    dur,
                                    consecutive_timeouts,
                                    MAX_CONSECUTIVE_TIMEOUTS,
                                    has_open
                                );
                                if has_open && consecutive_timeouts < MAX_CONSECUTIVE_TIMEOUTS {
                                    // Retry only on timeout, and only while the plan
                                    // has unfinished items: re-query to continue.
                                    continue;
                                }
                                // Nothing left to do (empty plan), or we've retried
                                // too many times: end the turn gracefully rather
                                // than hanging or looping.
                                return Ok(if has_open {
                                    format!(
                                        "(Response generation timed out after {} attempts; \
                                     some plan items remain open.)",
                                        MAX_CONSECUTIVE_TIMEOUTS
                                    )
                                } else {
                                    "(Response generation timed out.)".to_string()
                                });
                            }
                        }
                    }
                    None => {
                        Self::generate_with_compaction(
                            &state,
                            session_id,
                            &stream_sink,
                            &usage_sink,
                        )
                        .await
                    }
                }
            };

            // Refusals are terminal but can still consume tokens. Account
            // for them before returning the error (no retry or tool execution).
            let (usage, model_used) = match &result {
                Ok(response) => (response.usage.as_ref(), response.model_used.as_deref()),
                Err(AcpServerError::ProviderError(
                    drift_provider::DriftProviderError::ProviderRefusal { usage, model }
                    | drift_provider::DriftProviderError::MaxTokensNoOutput { usage, model, .. },
                )) => (usage.as_ref(), model.as_deref()),
                _ => (None, None),
            };
            // Accumulate per-turn token usage into the session and emit a
            // UsageUpdate notification. No-op when usage is absent.
            if let Some(usage) = usage {
                state
                    .session_manager
                    .add_token_usage(
                        session_id,
                        usage.input_tokens,
                        usage.output_tokens,
                        usage.cache_read_tokens,
                        usage.cache_creation_tokens,
                    )
                    .await;

                let turn_total = usage.total();
                tracing::info!(
                    target: "drift::usage",
                    input = usage.input_tokens,
                    output = usage.output_tokens,
                    cache_read = usage.cache_read_tokens,
                    cache_new = usage.cache_creation_tokens,
                    turn_total,
                    "per-turn token usage"
                );

                Self::send_usage_update(&state, session_id, usage, model_used, &usage_sink).await;
            }

            diagnostics.record_usage(usage);

            // HTTP 429 (rate limited / overloaded) handling. The 429 detail is
            // always surfaced to the user — nudge or not — because the raw
            // error would otherwise only show up as a generic turn failure.
            // Retrying is opt-in via `/nudge {429} <prompt>`: drift backs off
            // exponentially (1s, 2s, then a 4s cap), re-sends the configured
            // prompt, and re-queries. Any completed generation resets the
            // backoff counter.
            // Transient provider failures (gateway/overload rejections, and
            // the bodyless mid-stream 400 DeepSeek occasionally returns) are
            // retried in place with a short backoff before any other error
            // handling sees them: the same request unchanged usually
            // succeeds, so the user never needs to type "continue" to
            // recover a turn that failed for reasons unrelated to its
            // content. Bounded so a persistently broken provider still
            // surfaces its error instead of spinning.
            let result = match result {
                Err(AcpServerError::ProviderError(ref pe))
                    if drift_provider::is_transient(pe)
                        && consecutive_transients < MAX_TRANSIENT_RETRIES =>
                {
                    diagnostics.counts.transient_retries += 1;
                    consecutive_transients += 1;
                    let backoff = transient_backoff(consecutive_transients);
                    tracing::warn!(
                        "Transient provider failure for session {} ({}/{}), retrying in {:?}: {}",
                        session_id.0,
                        consecutive_transients,
                        MAX_TRANSIENT_RETRIES,
                        backoff,
                        pe
                    );
                    tokio::time::sleep(backoff).await;
                    continue; // re-query with the identical history
                }
                // Every retry attempt hit the identical failure (not a
                // one-off network blip resolving itself between attempts):
                // most often a genuinely permanent condition that merely
                // *looks* transient from its error shape alone (e.g. an
                // expired/revoked credential returning a bodyless
                // rejection on every attempt, observed in practice with a
                // ChatGPT-subscription or invalidated API key). Surfacing
                // the bare provider error here previously left the user
                // with no indication 3 retries had already been exhausted
                // against what is actually a persistent failure, not a
                // momentary one -- they would otherwise only see the last
                // attempt's own generic message with no "this already
                // retried and kept failing" signal.
                Err(AcpServerError::ProviderError(pe))
                    if drift_provider::is_transient(&pe)
                        && consecutive_transients >= MAX_TRANSIENT_RETRIES =>
                {
                    Err(AcpServerError::ProviderError(
                        drift_provider::DriftProviderError::InitializationError(format!(
                            "provider request failed identically on all {} attempts (not a \
                             one-off network blip) -- this usually means a persistent problem \
                             such as an expired/invalid credential rather than a transient \
                             outage: {pe}",
                            MAX_TRANSIENT_RETRIES + 1
                        )),
                    ))
                }
                other => other,
            };

            // The response ran into the output limit and nothing of it was
            // used. Left alone the model repeats the same oversized answer, so
            // say what happened and ask for smaller steps, a bounded number of
            // times.
            if let Err(AcpServerError::ProviderError(
                drift_provider::DriftProviderError::MaxTokensNoOutput { detail, .. },
            )) = &result
                && consecutive_output_limits < MAX_OUTPUT_LIMIT_RETRIES
            {
                consecutive_output_limits += 1;
                state
                    .session_manager
                    .add_message(session_id, Message::User(output_limit_notice(detail).into()))
                    .await?;
                continue;
            }

            // HTTP 429 (rate limited / overloaded) handling. The 429 detail is
            // always surfaced to the user — nudge or not — because the raw
            // error would otherwise only show up as a generic turn failure.
            // Retrying is opt-in via `/nudge {429} <prompt>`: drift backs off
            // exponentially (1s, 2s, then a 4s cap), re-sends the configured
            // prompt, and re-queries. Any completed generation resets the
            // backoff counter.
            let response = match result {
                Ok(resp) => {
                    if !resp.truncated {
                        consecutive_output_limits = 0;
                    }
                    consecutive_rate_limits = 0;
                    consecutive_transients = 0;
                    resp
                }
                Err(err) => {
                    let rate_limited = matches!(
                        &err,
                        AcpServerError::ProviderError(pe) if drift_provider::is_rate_limited(pe)
                    );
                    if !rate_limited {
                        return Err(err);
                    }
                    diagnostics.counts.rate_limit_retries += 1;
                    consecutive_rate_limits += 1;
                    tracing::warn!(
                        "Provider rate-limited session {} (HTTP 429, {} consecutive): {}",
                        session_id.0,
                        consecutive_rate_limits,
                        err
                    );
                    let current_model = state.model.read().await.clone();
                    Self::emit_rate_limit_notice(session_id, &current_model, &err, &usage_sink)
                        .await;

                    match state
                        .session_manager
                        .get_nudge(session_id, drift_core::NudgeCondition::RateLimited)
                        .await
                    {
                        Some(nudge) => {
                            tokio::time::sleep(rate_limit_backoff(consecutive_rate_limits)).await;
                            state
                                .session_manager
                                .add_message(session_id, Message::User(nudge.prompt.into()))
                                .await?;
                            diagnostics.counts.nudge_continuations += 1;
                            continue; // re-query the LLM
                        }
                        None => return Err(err),
                    }
                }
            };

            // Partition schema-only special tools from normal tool calls. The
            // special ones are intercepted here (async + SessionManager +
            // prompter in scope); aisdk's pre-executed placeholder results for
            // them are dropped so side effects are never reused. A response that
            // carries only `plan`/`ask_user` calls (no normal work) still falls
            // through below and re-queries the LLM, so a plan-only turn always
            // auto-continues into executing the plan rather than ending.
            // Calls the worker policy forbids are taken out here, before ANY path below could run
            // them or reuse a result a provider already produced for them (aisdk executes tools
            // inline). Each gets a refusal result in its original position.
            let (permitted_calls, refused_results) =
                Self::split_policy_refused(&state, &response.tool_calls);
            let refused_calls = response.tool_calls.len() - permitted_calls.len();
            // A call that asks for a background run is handled with the special tools: the turn
            // loop starts it as a task. (`code_exec` already is one; `shell_exec` and `script_exec`
            // are ordinary registry tools otherwise.)
            let (special_calls, normal_calls): (Vec<ToolCall>, Vec<ToolCall>) =
                permitted_calls.into_iter().partition(|tc| {
                    drift_tools::is_special_tool(&tc.name)
                        || crate::background_exec::wants_background(&tc.name, &tc.arguments)
                });

            if special_calls.is_empty() && normal_calls.is_empty() && refused_calls == 0 {
                // Usage is accounting metadata, not assistant content. Do not
                // record a blank assistant reply or return a silent success.
                if response.text.trim().is_empty()
                    && response.reasoning_content.as_deref().is_none_or(|r| r.trim().is_empty())
                {
                    tracing::warn!(
                        session = %session_id.0,
                        model = ?response.model_used,
                        usage = ?response.usage,
                        "Provider returned an empty-content response"
                    );
                    return Err(AcpServerError::ProviderError(
                        drift_provider::DriftProviderError::InitializationError(
                            "provider returned an empty response (no text, reasoning or tool calls); the provider may have ended generation or the stream may have failed".to_string(),
                        ),
                    ));
                }

                state
                    .session_manager
                    .add_message(session_id, Message::Assistant(response.text.clone().into()))
                    .await?;

                if let Err(e) = state
                    .session_manager
                    .record_event(
                        session_id,
                        TrajectoryEvent::Assistant {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            content: response.text.clone(),
                            reasoning_content: response.reasoning_content.clone(),
                        },
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to record assistant event for session {}: {}",
                        session_id.0,
                        e
                    );
                }

                // The text stops at the output limit, not where the model meant
                // to stop: let it go on, within the same bound as a response
                // that had to be discarded.
                if response.truncated && consecutive_output_limits < MAX_OUTPUT_LIMIT_RETRIES {
                    consecutive_output_limits += 1;
                    state
                        .session_manager
                        .add_message(session_id, Message::User(TRUNCATED_TEXT_NOTICE.into()))
                        .await?;
                    continue;
                }

                // Opt-in nudge (`/nudge`): the LLM ended a turn without tool
                // calls — if the session has a plan-not-empty nudge configured
                // and the plan still has open items, send the configured prompt
                // and re-query, repeating on every consecutive stall. (The
                // `429` nudge reacts to provider errors above, never to a
                // model that stopped calling tools.)
                if let Some(nudge) = state
                    .session_manager
                    .get_nudge(session_id, drift_core::NudgeCondition::PlanNotEmpty)
                    .await
                    && state.session_manager.has_open_plan_items(session_id).await
                {
                    state
                        .session_manager
                        .add_message(session_id, Message::User(nudge.prompt.into()))
                        .await?;
                    diagnostics.counts.nudge_continuations += 1;
                    continue; // re-query the LLM
                }

                // Opt-in one-shot continuation (`/nudge plan-not-empty-once`):
                // drift cannot tell a model that simply lost track of its
                // plan from one legitimately waiting on the user (e.g. a
                // confirmation), so this re-prompts at most once per turn,
                // explicitly inviting the model to say so if it's waiting on
                // purpose, rather than silently ending with work left undone.
                // Disabled unless the user explicitly configures it -- with
                // no `/nudge` set up, a stalled turn simply ends.
                if !default_plan_continuation_used
                    && state
                        .session_manager
                        .get_nudge(session_id, drift_core::NudgeCondition::PlanNotEmptyOnce)
                        .await
                        .is_some()
                    && state.session_manager.has_open_plan_items(session_id).await
                {
                    default_plan_continuation_used = true;
                    state
                        .session_manager
                        .add_message(
                            session_id,
                            Message::User(DEFAULT_PLAN_CONTINUATION_PROMPT.into()),
                        )
                        .await?;
                    diagnostics.counts.nudge_continuations += 1;
                    continue; // re-query the LLM, once
                }

                // `Stop` hooks: the turn is about to end with no more tool
                // calls queued and no nudge configured to keep it going. A
                // hook `deny` (Claude Code's exit-2/`block` contract) means
                // "don't stop yet" -- reuse the same nudge-continuation
                // mechanism as `/nudge plan-not-empty` to re-query with the
                // hook's reason as a fresh user message, rather than ending.
                if let Some(reason) = run_stop_hook(&state.hooks, session_id).await {
                    state
                        .session_manager
                        .add_message(session_id, Message::User(reason.into()))
                        .await?;
                    diagnostics.counts.stop_hook_continuations += 1;
                    continue; // re-query the LLM per the hook's request
                }

                return Ok(response.text);
            }

            // The turn made tool calls this iteration — real progress, so the
            // one-shot default continuation is available again if the model
            // stalls on a later iteration.
            default_plan_continuation_used = false;

            // Record tool use events before execution (all calls, including special)
            for tc in &response.tool_calls {
                if let Err(e) = state
                    .session_manager
                    .record_event(
                        session_id,
                        TrajectoryEvent::ToolUse {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            tool_name: tc.name.clone(),
                            arguments: tc.arguments.clone(),
                            tool_call_id: tc.id.clone(),
                            parent_tool_call_id: None,
                        },
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to record tool use event for session {}: {}",
                        session_id.0,
                        e
                    );
                }

                // Announce the tool invocation to the client so it can render
                // in-progress tool activity.
                send_tool_call_started(session_id, tc, &usage_sink);
            }

            // Pre-executed results from aisdk for normal (non-special) calls only.
            // Special-tool placeholder results are intentionally excluded here so
            // their no-op output is never fed back to the LLM as a real result.
            let normal_pre: Vec<ToolResult> = response
                .tool_results
                .iter()
                .filter(|r| !drift_tools::is_special_tool(&r.name))
                .filter(|r| Self::policy_refusal(&state, &r.name).is_none())
                .filter(|r| !Self::is_deferred_placeholder(r))
                .cloned()
                .collect();

            let ctx = Self::make_session_context(&state, session_id).await;
            // Client-side tool invoker for this session (None when no live
            // connection is registered -- chat mode or tests), threaded into
            // the execution paths below so registry-miss client-tool names
            // route to the connected ACP client.
            let turn_client_invoker = Self::client_tool_invoker(&state, &session_id.0).await;

            let turn_permission_mode = state.permissions.effective_mode(&session_id.0).await;
            let turn_bypass = turn_permission_mode.skips_permission_checks();
            let ask_owned = match &prompter {
                Some(p) if turn_permission_mode.wants_interactive_prompter() => {
                    let overlay = state.permissions.overlay_for(&session_id.0).await;
                    Some((Arc::clone(p), overlay))
                }
                _ => None,
            };
            // Shared ask-resolution handle: also used below for special calls
            // that themselves require permissions (currently only
            // `web_crawl`), so a permission granted via
            // `session/request_permission` for one call is honored for the
            // other within the same turn.
            let ask_for_special = ask_owned.as_ref().map(|(p, overlay)| AskResolution {
                base: &state.permissions.base,
                prompter: p.as_ref(),
                overlay: overlay.clone(),
                plan_mode: turn_permission_mode.blocks_mutations(),
            });
            // Ask mode must prompt for every permission gap regardless of
            // streaming. aisdk pre-executes tools inline via the *enforce*
            // policy (in both the streaming and non-streaming generation
            // paths) using the static `base` set: a gap (base allows neither)
            // is silently denied inline instead of asked. Only those gap calls
            // need ask-aware re-execution — we resolve them via
            // `session/request_permission` over stdio and honor the reply.
            // Every other call already ran inline successfully and is reused by
            // id: zero-permission built-ins, statically-allowed tools, and MCP
            // tools (which aren't in `tool_registry` at all). Re-running the
            // latter would double-execute side effects or fail with "Tool not
            // found". Outside ask mode, reuse aisdk's inline results when
            // present, else execute ourselves.
            let mut tool_results = if let Some(ask) = ask_for_special.as_ref() {
                let mut gap_calls: Vec<ToolCall> = Vec::new();
                let mut gap_indices: Vec<usize> = Vec::new();
                for (idx, tc) in normal_calls.iter().enumerate() {
                    if Self::needs_ask_resolution(
                        &state.tool_registry,
                        &state.permissions.base,
                        tc,
                        &ctx,
                    ) {
                        gap_indices.push(idx);
                        gap_calls.push(tc.clone());
                    }
                }
                let gap_results = if gap_calls.is_empty() {
                    Vec::new()
                } else {
                    Self::execute_tool_calls_with_hooks(
                        &state.tool_registry,
                        &state.mcp_client_manager,
                        &gap_calls,
                        Some(ask),
                        turn_bypass,
                        Some(&spill),
                        ctx.clone(),
                        &state.hooks,
                        state.default_tool_timeout,
                        turn_client_invoker.clone(),
                    )
                    .await
                };

                // Reassemble in original tool-call order.
                let mut by_index: HashMap<usize, ToolResult> =
                    gap_indices.into_iter().zip(gap_results).collect();
                let mut fallback_calls: Vec<ToolCall> = Vec::new();
                let mut fallback_indices: Vec<usize> = Vec::new();
                for (idx, tc) in normal_calls.iter().enumerate() {
                    if by_index.contains_key(&idx) {
                        continue;
                    }
                    let pre = tc
                        .id
                        .as_ref()
                        .and_then(|id| normal_pre.iter().find(|r| r.id.as_deref() == Some(id)));
                    match pre {
                        Some(result) => {
                            by_index.insert(idx, result.clone());
                        }
                        // No inline result to reuse (e.g. a provider path that
                        // doesn't pre-execute): run it ourselves, non-ask.
                        None => {
                            fallback_indices.push(idx);
                            fallback_calls.push(tc.clone());
                        }
                    }
                }
                if !fallback_calls.is_empty() {
                    let fallback = Self::execute_tool_calls_with_hooks(
                        &state.tool_registry,
                        &state.mcp_client_manager,
                        &fallback_calls,
                        None,
                        turn_bypass,
                        Some(&spill),
                        ctx.clone(),
                        &state.hooks,
                        state.default_tool_timeout,
                        turn_client_invoker.clone(),
                    )
                    .await;
                    for (idx, result) in fallback_indices.into_iter().zip(fallback) {
                        by_index.insert(idx, result);
                    }
                }
                (0..normal_calls.len())
                    .map(|i| {
                        by_index.remove(&i).expect("every tool call resolves to exactly one result")
                    })
                    .collect::<Vec<_>>()
            } else if !normal_pre.is_empty() {
                // aisdk already executed these calls inline (outside this
                // function's Phase 1/2) before hooks ever saw them -- a
                // `PreToolUse`/`PostToolUse` hook configured for one of these
                // tool names will not fire on this path. Only the ask-mode
                // gap/fallback paths above and the no-pre-results path below
                // route through `execute_tool_calls_with_hooks`.
                normal_pre
            } else {
                Self::execute_tool_calls_with_hooks(
                    &state.tool_registry,
                    &state.mcp_client_manager,
                    &normal_calls,
                    None,
                    turn_bypass,
                    Some(&spill),
                    ctx.clone(),
                    &state.hooks,
                    state.default_tool_timeout,
                    turn_client_invoker.clone(),
                )
                .await
            };

            // Execute special calls out-of-band and append results.
            let code_context =
                if special_calls.iter().any(|tc| tc.name == drift_tools::CODE_EXEC_TOOL_NAME) {
                    Some(crate::code_exec::CallContext {
                        state: state.clone(),
                        session_context: ctx.clone(),
                        ask: ask_owned.as_ref().map(|(p, overlay)| crate::code_exec::AskOwned {
                            prompter: Arc::clone(p),
                            overlay: overlay.clone(),
                            plan_mode: turn_permission_mode.blocks_mutations(),
                        }),
                        bypass: turn_bypass,
                        spill: spill.clone(),
                        client_invoker: turn_client_invoker.clone(),
                        sink: usage_sink.as_ref().map(|tx| tx.downgrade()),
                        parent_tool_call_id: None,
                    })
                } else {
                    None
                };
            for tc in &special_calls {
                let result = Self::execute_special_tool(
                    &state,
                    session_id,
                    &user_prompter,
                    &usage_sink,
                    ask_for_special.as_ref(),
                    code_context.as_ref(),
                    tc,
                )
                .await;
                tool_results.push(result);
            }

            tool_results.extend(refused_results);

            // Reorder merged results to match response.tool_calls order by id
            // (special + normal). Falls back to name match when id is absent.
            let ordered_results = Self::results_in_call_order(&response.tool_calls, tool_results);
            // Results that bypassed `execute_tool_calls_inner` — aisdk's
            // pre-executed inline results (reused by id) and special-tool
            // results appended out-of-band — still need the size check.
            // Already-spilled results carry a tiny pointer text, so
            // re-applying here is a no-op for them.
            let mut tool_results: Vec<ToolResult> =
                ordered_results.into_iter().map(|r| spill.apply(r)).collect();

            // Observed in call order, with the arguments each result answered.
            let observed: Vec<crate::stall_detector::Observed<'_>> = tool_results
                .iter()
                .filter_map(|r| {
                    let call = response.tool_calls.iter().find(|c| match (&c.id, &r.id) {
                        (Some(a), Some(b)) => a == b,
                        _ => c.name == r.name,
                    })?;
                    Some(crate::stall_detector::Observed {
                        name: &call.name,
                        arguments: &call.arguments,
                        is_error: r.is_error,
                    })
                })
                .collect();
            if let Some(notice) = stall.observe(&observed) {
                tracing::info!(session = %session_id.0, "{notice}");
                if let Some(last) = tool_results.last_mut() {
                    attach_notice(&mut last.content, &notice);
                }
            }

            // Record tool result events
            for result in &tool_results {
                if let Err(e) = state
                    .session_manager
                    .record_event(
                        session_id,
                        TrajectoryEvent::ToolResult {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            tool_name: result.name.clone(),
                            content: result.content.clone(),
                            is_error: result.is_error,
                            tool_call_id: result.id.clone(),
                            parent_tool_call_id: None,
                        },
                    )
                    .await
                {
                    tracing::warn!(
                        "Failed to record tool result event for session {}: {}",
                        session_id.0,
                        e
                    );
                }

                // The change this call made, if any (recorded by the registry
                // when the tool ran). Claimed unconditionally so a failed or
                // unannounced call can never leave one behind to be mistaken
                // for a later identical call's.
                let change =
                    Self::claim_file_change(&state, session_id, result, &response.tool_calls);

                // Report the tool outcome (completed/failed) to the client.
                send_tool_call_completed(session_id, result, change.as_ref(), &usage_sink);

                // Kept so a reloaded session can show the same diff.
                if let Some(report) = change.as_ref().filter(|_| !result.is_error) {
                    let id = acp_tool_call_id(&result.id, &result.name);
                    if let Err(e) = state
                        .session_manager
                        .record_change(
                            session_id,
                            crate::tool_diff::to_record(id.0.as_ref(), report),
                        )
                        .await
                    {
                        tracing::warn!(
                            "Failed to persist file change for session {}: {}",
                            session_id.0,
                            e
                        );
                    }
                }
            }

            // Whatever the registry recorded for this batch and nobody claimed
            // (a hook-rewritten call, say) is stale now. Turns of one session
            // never overlap, so nothing live is dropped; this keeps the
            // recorder from carrying one batch's leftovers into the next.
            state.tool_registry.changes().discard_session(&session_id.0);

            // Appended as a single atomic batch (not one `add_message` call
            // per message): a background task's completion message (e.g.
            // `web_crawl`) can be appended concurrently from another task,
            // and if it lands between an assistant tool-call message and its
            // paired tool-result message, providers requiring strict
            // adjacency (DeepSeek and other OpenAI-compatible APIs) reject
            // every subsequent request built from that history with a 400.
            let mut turn_messages = Self::create_assistant_tool_call_messages(
                &response.text,
                &response.tool_calls,
                response.reasoning_content.as_deref(),
                Self::effective_requires_reasoning_content(&state, session_id).await,
                response.provider_replay.as_ref(),
            );
            turn_messages.extend(tool_results.iter().map(Self::create_tool_message));
            state.session_manager.add_messages(session_id, turn_messages).await?;
        }
    }

    /// Claims the file change the registry recorded for `result`'s call.
    ///
    /// The registry records a change when a tool runs, keyed by session, tool
    /// name and the exact input it ran with; the input is recovered here from
    /// the tool call this result answers.
    ///
    /// A call whose arguments a `PreToolUse` hook rewrote ran with the rewritten
    /// input, which this does not see, so it finds nothing and that call simply
    /// shows no diff. Falling back to "the nearest report for the same tool"
    /// would risk attaching one parallel call's diff to another's, and a wrong
    /// diff is worse than a missing one. `None` when the call changed no file.
    pub(crate) fn claim_file_change(
        state: &ServerState,
        session_id: &DriftSessionId,
        result: &ToolResult,
        calls: &[ToolCall],
    ) -> Option<drift_tools::ChangeReport> {
        let recorder = state.tool_registry.changes();
        let call = calls.iter().find(|c| match (&c.id, &result.id) {
            (Some(a), Some(b)) => a == b,
            _ => c.name == result.name,
        })?;
        recorder.claim(&session_id.0, &call.name, &call.arguments)
    }

    /// Whether a tool call must go through ask-aware resolution in ask mode.
    /// True only when the tool is in the registry, requires at least one
    /// permission, and the static `base` policy does not already allow all of
    /// them — i.e. aisdk's inline enforce pass would have denied it, so its
    /// pre-executed result is a denial we must replace. Statically-allowed
    /// tools, zero-permission tools, and MCP tools (absent from the registry)
    /// return `false`: their inline result is reused instead.
    fn needs_ask_resolution(
        registry: &Arc<ToolRegistry>,
        base: &PermissionSet,
        tool_call: &ToolCall,
        ctx: &SessionContext,
    ) -> bool {
        let required = registry.required_permissions(&tool_call.name, &tool_call.arguments, ctx);
        if required.is_empty() {
            return false;
        }
        required.iter().any(|p| base.classify(p) != Decision::Allow)
    }

    /// Parses a `plan` tool-call argument object into a `PlanOp`. Returns a
    /// human-readable error for unknown ops, missing required ids, or invalid
    /// status strings.
    fn parse_plan_op(args: &serde_json::Value) -> Result<drift_core::plan::PlanOp, String> {
        use drift_core::plan::{PlanItemStatus, PlanOp};
        let op = args.get("op").and_then(|v| v.as_str()).ok_or("missing 'op'")?;
        let parse_status = |args: &serde_json::Value| -> Result<Option<PlanItemStatus>, String> {
            match args.get("status").and_then(|v| v.as_str()) {
                None => Ok(None),
                Some("open") => Ok(Some(PlanItemStatus::Open)),
                Some("in_progress") => Ok(Some(PlanItemStatus::InProgress)),
                Some("closed") => Ok(Some(PlanItemStatus::Closed)),
                Some(other) => Err(format!("invalid status '{other}'")),
            }
        };
        let id =
            |args: &serde_json::Value| args.get("id").and_then(|v| v.as_u64()).map(|n| n as u32);
        let order = args.get("order").and_then(|v| v.as_u64()).map(|n| n as u32);
        let content = args.get("content").and_then(|v| v.as_str()).map(|s| s.to_string());
        match op {
            "add" => {
                let content = content.ok_or("'add' requires 'content'")?;
                Ok(PlanOp::Add { content, order })
            }
            "update" => {
                let id = id(args).ok_or("'update' requires 'id'")?;
                Ok(PlanOp::Update { id, content, order, status: parse_status(args)? })
            }
            "close" => {
                let id = id(args).ok_or("'close' requires 'id'")?;
                Ok(PlanOp::Close { id })
            }
            "list" => Ok(PlanOp::List),
            other => Err(format!("unknown op '{other}'")),
        }
    }

    /// Executes a schema-only special tool (`plan` or `ask_user`) out-of-band.
    /// Returns the synthetic `ToolResult` to feed back to the LLM. Never panics
    /// on bad input — returns a structured error result so the LLM self-corrects.
    /// Takes the calls this process's worker policy forbids out of `calls`. Returns the calls that may
    /// proceed and, for each forbidden one, the refusal result the model is shown. Every path that
    /// executes model-requested tools starts here, so no path can run a forbidden tool.
    fn split_policy_refused(
        state: &ServerState,
        calls: &[ToolCall],
    ) -> (Vec<ToolCall>, Vec<ToolResult>) {
        let (refused, permitted): (Vec<ToolCall>, Vec<ToolCall>) =
            calls.iter().cloned().partition(|tc| Self::policy_refusal(state, &tc.name).is_some());
        let results = refused
            .iter()
            .map(|tc| ToolResult {
                name: tc.name.clone(),
                content: serde_json::json!({
                    "error": Self::policy_refusal(state, &tc.name).unwrap_or_default()
                }),
                is_error: true,
                id: tc.id.clone(),
            })
            .collect();
        (permitted, results)
    }

    /// Puts `results` back in the order of the `calls` they answer (matching by call id, else by
    /// tool name). A call with no result gets an error result, so the model always gets one answer
    /// per call it made.
    fn results_in_call_order(calls: &[ToolCall], mut results: Vec<ToolResult>) -> Vec<ToolResult> {
        calls
            .iter()
            .map(|tc| {
                let pos = results.iter().position(|r| match (&r.id, &tc.id) {
                    (Some(a), Some(b)) => a == b,
                    _ => r.name == tc.name,
                });
                match pos {
                    Some(i) => results.remove(i),
                    None => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({ "error": "no result produced" }),
                        is_error: true,
                        id: tc.id.clone(),
                    },
                }
            })
            .collect()
    }

    /// Why `tool` may not run under this process's worker policy, or `None` when it may.
    /// The message is what the model is shown, so it names the tool and the reason.
    /// Every tool a script may name: the registry's, MCP's, and the client-side ones, sorted so the
    /// list is the same on every call.
    async fn script_callable_tools(state: &ServerState) -> Vec<String> {
        let mut names: Vec<String> = state.tool_registry.list();
        if let Ok(mcp) = state.mcp_client_manager.list_tools_with_schema().await {
            names.extend(mcp.into_iter().map(|t| t.name));
        }
        names.sort();
        names.dedup();
        names
    }

    pub(crate) fn policy_refusal(state: &ServerState, tool: &str) -> Option<String> {
        let policy = state.config.worker_policy.as_ref()?;
        policy.is_tool_disabled(tool).then(|| {
            format!(
                "the {tool} tool is disabled by the policy this agent runs under and cannot be used"
            )
        })
    }

    async fn execute_special_tool(
        state: &ServerState,
        session_id: &DriftSessionId,
        user_prompter: &Option<Arc<dyn drift_tools::UserPrompter>>,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
        ask: Option<&AskResolution<'_>>,
        code: Option<&crate::code_exec::CallContext>,
        tc: &ToolCall,
    ) -> ToolResult {
        let err_result = |msg: String| ToolResult {
            name: tc.name.clone(),
            content: serde_json::json!({ "error": msg }),
            is_error: true,
            id: tc.id.clone(),
        };
        // A supervisor's policy can forbid a tool outright. This is the point the tool RUNS, so
        // it holds however the model came to name it: hiding it from the tool list would not,
        // because the loop dispatches special tools by name straight from the model's reply.
        if let Some(refusal) = Self::policy_refusal(state, &tc.name) {
            return err_result(refusal);
        }
        if crate::background_exec::wants_background(&tc.name, &tc.arguments) {
            return Self::start_background_exec(state, session_id, ask, code, tc).await;
        }
        match tc.name.as_str() {
            n if n == drift_tools::CODE_EXEC_TOOL_NAME => {
                let Some(code) = code else {
                    return err_result("code_exec is not available here".to_string());
                };
                let Some(source) = tc.arguments.get("source").and_then(|v| v.as_str()) else {
                    return err_result("code_exec needs a `source` string".to_string());
                };
                let tool_names = Self::script_callable_tools(state).await;
                // The script's calls are reported as nested under this one. Without an id of its
                // own the call is known by its name, as `acp_tool_call_id` does for any call.
                let mut code = code.clone();
                code.parent_tool_call_id = Some(
                    tc.id.clone().unwrap_or_else(|| drift_tools::CODE_EXEC_TOOL_NAME.to_string()),
                );
                crate::code_exec::into_result(
                    tc,
                    crate::code_exec::run_within(
                        &code,
                        source,
                        &tool_names,
                        crate::code_exec::foreground_budget(&tc.arguments),
                    )
                    .await,
                )
            }
            n if n == drift_tools::COMPACT_TOOL_NAME => {
                let keep = std::cmp::max(2, state.compaction.keep_recent_messages);
                match Self::compact_once(state, session_id, keep, usage_sink).await {
                    Ok(0) => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({
                            "summarized": 0,
                            "note": "nothing to compact"
                        }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Ok(n) => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({ "summarized": n, "kept_recent": keep }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(e) => err_result(e.to_string()),
                }
            }
            n if n == drift_tools::PLAN_TOOL_NAME => {
                let op = match Self::parse_plan_op(&tc.arguments) {
                    Ok(op) => op,
                    Err(e) => return err_result(e),
                };
                match state.session_manager.apply_plan_op(session_id, op).await {
                    // `add`/`update`/`close` only ever touch one item — echo
                    // back just that item (full content/status included) so
                    // the model isn't handed the entire plan on every single
                    // mutation. `list` is a genuine read of everything, so it
                    // keeps returning the full sorted plan.
                    Ok(drift_core::plan::PlanOpResult::Item(item)) => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({ "item": item }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Ok(drift_core::plan::PlanOpResult::List(plan)) => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({ "plan": plan }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(e) => err_result(e.to_string()),
                }
            }
            n if n == drift_tools::ASK_USER_TOOL_NAME => {
                let question =
                    tc.arguments.get("question").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let options: Vec<String> = tc
                    .arguments
                    .get("options")
                    .and_then(|v| v.as_array())
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(|s| s.to_string())).collect())
                    .unwrap_or_default();
                if options.len() < 2 || options.len() > 4 {
                    return err_result("ask_user requires 2-4 string options".to_string());
                }
                match user_prompter {
                    Some(p) => match p.ask_question(&question, &options).await {
                        Some(answer) => ToolResult {
                            name: tc.name.clone(),
                            content: serde_json::json!({
                                "answer": answer.label,
                                "extra": answer.extra
                            }),
                            is_error: false,
                            id: tc.id.clone(),
                        },
                        None => ToolResult {
                            name: tc.name.clone(),
                            content: serde_json::json!({
                                "answer": null,
                                "note": "user cancelled or did not answer; proceed with best judgment"
                            }),
                            is_error: false,
                            id: tc.id.clone(),
                        },
                    },
                    None => ToolResult {
                        name: tc.name.clone(),
                        content: serde_json::json!({
                            "answer": null,
                            "note": "no interactive user available; proceed with best judgment"
                        }),
                        is_error: false,
                        id: tc.id.clone(),
                    },
                }
            }
            n if n == drift_tools::SCHEDULE_WAKEUP_TOOL_NAME => {
                match Self::parse_schedule_wakeup(&tc.arguments) {
                    Ok(mut req) => {
                        // Dedup recurring chains: a model driving an
                        // autonomous loop tends to re-call schedule_wakeup
                        // every turn. A recurring request for this session
                        // with the same interval as an already-running chain
                        // merges into it -- its prompt is unioned into the
                        // chain's shared prompt list (skipped if identical)
                        // -- instead of stacking a parallel infinite chain
                        // that would multiply wakeups.
                        if req.recurring {
                            let mut active = state.active_wakeups.lock().await;
                            let chains = active.entry(session_id.0.clone()).or_default();
                            chains.retain(|c| !c.cancel_token.is_cancelled());
                            if let Some(existing) = chains
                                .iter()
                                .find(|c| same_wakeup_interval(c.delay_seconds, req.delay_seconds))
                            {
                                let merged = {
                                    let mut prompts =
                                        existing.prompts.write().unwrap_or_else(|p| p.into_inner());
                                    if !prompts.contains(&req.prompt) {
                                        prompts.push(req.prompt.clone());
                                    }
                                    prompts.len()
                                };
                                return ToolResult {
                                    name: tc.name.clone(),
                                    content: serde_json::json!({
                                        "scheduled": true,
                                        "merged_into_existing": true,
                                        "delay_seconds": existing.delay_seconds,
                                        "task_id": existing.task_id,
                                        "merged_prompt_count": merged,
                                        "note": "A recurring wakeup with this interval is already \
                                            running for this session; your prompt was merged into \
                                            it instead of scheduling a duplicate chain. Cancel \
                                            with /task cancel <task_id>.",
                                    }),
                                    is_error: false,
                                    id: tc.id.clone(),
                                };
                            }
                        }

                        let description = format!(
                            "wakeup in {}s ({}): {}",
                            req.delay_seconds,
                            if req.recurring { "recurring" } else { "once" },
                            req.reason,
                        );
                        let (task_id, cancel_token, progress) = state
                            .session_manager
                            .register_background_task(session_id, "schedule_wakeup", description)
                            .await;
                        if req.recurring {
                            let prompts =
                                Arc::new(std::sync::RwLock::new(vec![req.prompt.clone()]));
                            req.shared_prompts = Some(Arc::clone(&prompts));
                            state
                                .active_wakeups
                                .lock()
                                .await
                                .entry(session_id.0.clone())
                                .or_default()
                                .push(ActiveRecurringWakeup {
                                    task_id: task_id.clone(),
                                    delay_seconds: req.delay_seconds,
                                    prompts,
                                    cancel_token: cancel_token.clone(),
                                });
                        }
                        Self::spawn_scheduled_wakeup(
                            state.clone(),
                            session_id.clone(),
                            req.clone(),
                            Some(WakeupTaskRegistration {
                                task_id: task_id.clone(),
                                cancel_token,
                                progress,
                            }),
                        );
                        ToolResult {
                            name: tc.name.clone(),
                            content: serde_json::json!({
                                "scheduled": true,
                                "delay_seconds": req.delay_seconds,
                                "reason": req.reason,
                                "recurring": req.recurring,
                                "task_id": task_id,
                                "note": "Listed under /task; cancel with /task cancel <task_id>.",
                            }),
                            is_error: false,
                            id: tc.id.clone(),
                        }
                    }
                    Err(e) => err_result(e),
                }
            }
            n if n == drift_tools::WEB_CRAWL_TOOL_NAME => {
                // Unlike normal tool calls, `web_crawl` is intercepted here
                // and never passes through `execute_tool_calls_inner`'s own
                // gap-resolution path. In `PermissionMode::Ask` with a live
                // prompter, resolve its permissions the same way a normal
                // tool call's gaps would be resolved — via
                // `session/request_permission` — so an interactively granted
                // permission actually takes effect; otherwise (enforce mode,
                // or ask mode without a live connection) fall through to
                // `None`, deferring to `execute_checked_with`'s own registry
                // policy + bypass semantics inside `spawn_web_crawl`, exactly
                // as a normal tool call would be checked outside ask mode.
                let effective_permissions = if let Some(ask) = ask {
                    let special_ctx = Self::make_session_context(state, session_id).await;
                    let required = state.tool_registry.required_permissions(
                        &tc.name,
                        &tc.arguments,
                        &special_ctx,
                    );
                    let mut eff = PermissionSet::new();
                    for perm in &required {
                        let call = PromptedCall {
                            id: tc.id.clone(),
                            name: tc.name.clone(),
                            input: tc.arguments.clone(),
                        };
                        match drift_tools::resolve_permission_with_mode(
                            ask.base,
                            ask.overlay.as_ref(),
                            ask.prompter,
                            &call,
                            perm,
                            ask.plan_mode,
                        )
                        .await
                        {
                            ResolvedPermission::Allow => eff.allow(perm.to_pattern_string()),
                            ResolvedPermission::Deny { reason, always } => {
                                return err_result(permission_denied_message(
                                    &tc.name,
                                    reason.as_deref(),
                                    always,
                                ));
                            }
                        }
                    }
                    Some(eff)
                } else if state
                    .permissions
                    .effective_mode(&session_id.0)
                    .await
                    .skips_permission_checks()
                {
                    // `ask` is `None` here for two different reasons: plain
                    // `enforce` mode (no live prompter at all, in which case
                    // falling through to `execute_checked_with_progress`'s
                    // own registry-static policy inside `spawn_web_crawl` is
                    // correct and intentional) and a session whose
                    // *effective* mode is `bypass` (in which case that same
                    // fallback would wrongly enforce against a policy that
                    // predates any later `session/set_mode` switch). An
                    // explicit allow-everything set distinguishes the two.
                    Some(PermissionSet::from_allowed_patterns(["*"]))
                } else {
                    None
                };

                let description = format!(
                    "crawling {} -> {}",
                    tc.arguments.get("url").and_then(|v| v.as_str()).unwrap_or("?"),
                    tc.arguments.get("destination").and_then(|v| v.as_str()).unwrap_or("?"),
                );
                let (task_id, cancel_token, progress) = state
                    .session_manager
                    .register_background_task(session_id, "web_crawl", description)
                    .await;
                Self::spawn_web_crawl(
                    state.clone(),
                    session_id.clone(),
                    tc.arguments.clone(),
                    effective_permissions,
                    task_id.clone(),
                    cancel_token,
                    progress,
                );
                ToolResult {
                    name: tc.name.clone(),
                    content: serde_json::json!({
                        "status": "started",
                        "task_id": task_id,
                        "note": "Crawling in the background; use /task to check progress. \
                                 Results will be added to the conversation when it finishes."
                    }),
                    is_error: false,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::SESSION_INFO_UPDATE_TOOL_NAME => {
                let title = tc.arguments.get("title").and_then(|v| v.as_str());
                let Some(title) = title else {
                    // Nothing to update -- every field is optional, but an
                    // empty call is still a no-op the model should learn
                    // from rather than silently succeed at doing nothing.
                    return err_result(
                        "session_info_update requires at least one field (e.g. 'title')"
                            .to_string(),
                    );
                };
                if let Err(e) =
                    state.session_manager.set_session_title(session_id, title.to_string()).await
                {
                    tracing::warn!(
                        "Failed to persist session title for session {}: {}",
                        session_id.0,
                        e
                    );
                }
                send_session_info_update(session_id, title, usage_sink);
                ToolResult {
                    name: tc.name.clone(),
                    content: serde_json::json!({ "updated": ["title"] }),
                    is_error: false,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::DELEGATE_TOOL_NAME => {
                let prompt = tc.arguments.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
                if prompt.trim().is_empty() {
                    return err_result("delegate requires a non-empty 'prompt'".to_string());
                }
                let provider_name =
                    tc.arguments.get("provider").and_then(|v| v.as_str()).map(str::to_string);

                // Resolves this delegation's own permission mode BEFORE
                // creating the sub-session, so a bad explicit override is
                // rejected up front rather than after already having
                // spawned it. An explicit `permission_mode` argument wins;
                // omitted, the delegation inherits the PARENT session's own
                // effective mode (its `session/set_mode`/`/mode` override,
                // or the server default if it never set one) -- without
                // this, a delegation created from a session already running
                // in `bypass`/`auto_approve`/`plan` would silently fall back
                // to the server's own configured default (typically
                // `enforce`), denying tool calls the parent session would
                // have allowed and surfacing as a confusing permission
                // failure inside an otherwise-working session. `ask` is
                // downgraded to `auto_approve`: a delegation has no live
                // client connection to interactively prompt (see
                // `spawn_delegate`'s `run_tool_calling_loop` call, which
                // passes no prompter), so an inherited or requested `ask`
                // would otherwise deny every gap outright with no way to
                // ever approve one.
                let requested_mode =
                    match tc.arguments.get("permission_mode").and_then(|v| v.as_str()) {
                        Some(id) => match crate::config::PermissionMode::from_wire_id(id) {
                            Some(mode) => Some(mode),
                            None => {
                                let known = crate::config::PermissionMode::ALL
                                    .iter()
                                    .map(|m| m.wire_id())
                                    .collect::<Vec<_>>()
                                    .join(", ");
                                return err_result(format!(
                                    "delegate: unknown permission_mode '{id}'; known modes: {known}"
                                ));
                            }
                        },
                        None => None,
                    };
                let parent_mode = state.permissions.effective_mode(&session_id.0).await;
                let delegation_mode = match requested_mode.unwrap_or(parent_mode) {
                    crate::config::PermissionMode::Ask => {
                        crate::config::PermissionMode::AutoApprove
                    }
                    other => other,
                };

                // Allocated up front (before the sub-session itself is
                // created) so the sub-session's own id can be DERIVED from
                // it below, rather than the two being independently
                // generated (one a small monotonic counter, the other a
                // random UUID) with no relationship to each other -- which
                // made the friendly `/delegate <id>` handle and the actual
                // persisted session id on disk look like two unrelated
                // identifiers for what a user perceives as one thing.
                if let Some(why) = Self::mode_refusal(state, delegation_mode.wire_id()) {
                    return err_result(format!("delegate: {why}"));
                }
                let deleg_id = state.session_manager.allocate_delegation_id(session_id).await;
                let sub_id = DriftSessionId(format!("{}-{deleg_id}", session_id.0));
                state
                    .session_manager
                    .create_delegation_session(session_id, &sub_id.0, "Delegation".to_string())
                    .await;
                state.permissions.set_mode_override(&sub_id.0, delegation_mode).await;
                // A system message is not optional here: some providers
                // (concretely, Anthropic's native OAuth/bearer client)
                // require a specific identity string as the first system
                // block for their own OAuth gate check to pass -- a
                // request with no system block at all is rejected, and
                // observed in practice to come back as a generic HTTP 429
                // `rate_limit_error` rather than a clearer auth error,
                // easily mistaken for real rate limiting. Every other
                // session-creating path (`handle_new_session`,
                // `ensure_system_message`) already seeds this; a
                // delegation's sub-session is a real session too and must
                // not skip it just because it's created programmatically
                // rather than via `session/new`.
                let default_system_prompt = Self::build_default_system_prompt(state, &sub_id).await;
                if let Err(e) = state
                    .session_manager
                    .add_message(&sub_id, Message::System(default_system_prompt.as_str().into()))
                    .await
                {
                    return err_result(format!(
                        "delegate: failed to seed sub-session system prompt: {e}"
                    ));
                }
                if let Err(e) =
                    state.session_manager.add_message(&sub_id, Message::User(prompt.into())).await
                {
                    return err_result(format!("delegate: failed to seed sub-session prompt: {e}"));
                }

                // Only install an explicit override when `provider` was
                // given. When omitted, the sub-session simply has no entry
                // in `provider_overrides` at all, so `effective_provider`
                // falls back to the server default exactly like any other
                // session with no override -- this deliberately does NOT
                // snapshot the *parent* session's own current override,
                // since that's a separate, session-scoped `_cc.leafai/provider/set`
                // concern the delegate tool has no need to duplicate.
                if let Some(name) = &provider_name {
                    let config = match state
                        .config
                        .latest()
                        .build_provider_config_for_named_provider(name, None, None, None, &[])
                    {
                        Ok(config) => config,
                        Err(e) => {
                            return err_result(format!(
                                "delegate: unknown or invalid provider '{name}': {e}"
                            ));
                        }
                    };
                    let model = config.model.clone();
                    let api_key_suffix = mask_api_key_suffix(config.api_key.as_deref());
                    // Read off `config` before `DriftProvider::new` consumes
                    // it: this delegation's own provider may require
                    // `reasoning_content` differently than the server's
                    // startup default (e.g. a DeepSeek-default server
                    // delegating to Anthropic, or vice versa) -- see
                    // `SessionProviderOverride::requires_reasoning_content`'s
                    // doc for the corruption this prevents.
                    let requires_reasoning_content = config.effective_requires_reasoning_content();
                    let max_generations_per_turn = config.effective_max_generations_per_turn();
                    let override_config = Arc::new(config.clone());
                    let provider = match DriftProvider::new(config) {
                        Ok(provider) => {
                            Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>
                        }
                        Err(e) => {
                            return err_result(format!(
                                "delegate: failed to build provider '{name}': {e}"
                            ));
                        }
                    };
                    state.provider_overrides.lock().await.insert(
                        sub_id.0.clone(),
                        SessionProviderOverride {
                            provider,
                            model,
                            api_key_suffix,
                            requires_reasoning_content,
                            max_generations_per_turn,
                            config: override_config,
                        },
                    );
                }

                // Delegations otherwise have no rate-limit resilience at
                // all: unlike a top-level `session/prompt` turn, whose
                // `{429}` nudge is an explicit opt-in the user configures,
                // a delegation's sub-session is created here with no nudge
                // configuration whatsoever, so its very first HTTP 429
                // would be immediately fatal (see `run_tool_calling_loop`'s
                // handling: a `RateLimited` nudge retries with capped
                // exponential backoff forever, `None` returns the error
                // outright). Auto-configuring it here reuses that exact
                // same, already-tested retry machinery for every
                // delegation without requiring separate retry logic.
                state
                    .session_manager
                    .set_nudge(
                        &sub_id,
                        drift_core::NudgeConfig {
                            condition: drift_core::NudgeCondition::RateLimited,
                            prompt: "Continue the task.".to_string(),
                            timeout_secs: None,
                        },
                    )
                    .await;

                let (deleg_id, cancel_token, mailbox_rx, queue) = state
                    .session_manager
                    .register_delegation(
                        session_id,
                        deleg_id,
                        sub_id.clone(),
                        prompt.to_string(),
                        provider_name.clone(),
                    )
                    .await;
                Self::spawn_delegate(
                    state.clone(),
                    session_id.clone(),
                    sub_id.clone(),
                    deleg_id.clone(),
                    cancel_token,
                    mailbox_rx,
                    queue,
                );
                ToolResult {
                    name: tc.name.clone(),
                    content: serde_json::json!({
                        "status": "started",
                        "delegation_id": deleg_id,
                        "sub_session_id": sub_id.0,
                        "note": "Running in the background as its own multi-turn session; \
                                 use /delegate <id> to check on it, or /delegate \
                                 to list every delegation this session has started."
                    }),
                    is_error: false,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::DELEGATION_CHECK_TOOL_NAME => {
                let deleg_id = tc.arguments.get("id").and_then(|v| v.as_str()).unwrap_or("");
                if deleg_id.trim().is_empty() {
                    return err_result("delegation_check requires a non-empty 'id'".to_string());
                }
                let Some(deleg) = state.session_manager.get_delegation(session_id, deleg_id).await
                else {
                    return err_result(format!("no such delegation: {deleg_id}"));
                };

                let status_label = format!("{:?}", deleg.status).to_lowercase();
                let queued: Vec<String> = {
                    let q = deleg.queue.read().await;
                    q.iter().map(|m| m.rendered.clone()).collect()
                };

                let message = tc.arguments.get("message").and_then(|v| v.as_str());
                let send_result = match message {
                    None => None,
                    Some(text) if text.trim().is_empty() => None,
                    Some(text) => Some(deleg.mailbox_tx.send(Message::User(text.into()))),
                };

                ToolResult {
                    name: tc.name.clone(),
                    content: serde_json::json!({
                        "id": deleg.id,
                        "sub_session_id": deleg.sub_session_id.0,
                        "prompt": deleg.prompt,
                        "provider": deleg.provider_name,
                        "status": status_label,
                        "summary": deleg.result_summary,
                        "queued_output": queued,
                        "message_sent": send_result.as_ref().map(|r| r.is_ok()),
                        "message_error": send_result.as_ref().and_then(|r| {
                            r.as_ref().err().map(|_| {
                                "delegation is no longer running; its background loop has \
                                 already exited, so this message was not delivered"
                                    .to_string()
                            })
                        }),
                    }),
                    is_error: false,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::AGENT_PEERS_TOOL_NAME => {
                match crate::agent_conn::list_peers().await {
                    Ok(content) => ToolResult {
                        name: tc.name.clone(),
                        content,
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(error) => err_result(error),
                }
            }
            n if n == drift_tools::AGENT_OPEN_TOOL_NAME => {
                let draft = match crate::agent_peers::PeerDraft::from_tool_args(&tc.arguments) {
                    Ok(draft) => draft,
                    Err(error) => return err_result(error.to_string()),
                };
                let prompter = user_prompter.as_ref().map(|p| p.as_ref());
                match crate::agent_conn::open_peer(&session_id.0, draft, prompter).await {
                    Ok(content) => ToolResult {
                        name: tc.name.clone(),
                        content,
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(error) => err_result(error),
                }
            }
            n if n == drift_tools::SESSION_LIST_TOOL_NAME => {
                let depth = crate::agent_conn::session_depth(&session_id.0);
                let mut entries = Vec::new();
                for e in state.session_manager.list_active_session_entries().await {
                    let target = &e.metadata.id;
                    if !Self::local_prompt_access(state, &session_id.0, target, depth) {
                        continue;
                    }
                    entries.push(serde_json::json!({"session_id":target,"title":e.metadata.name,"cwd":e.metadata.cwd,
                        "running":state.cancellations.lock().await.get(target).is_some_and(|t|!t.is_cancelled()),
                        "queue_length":state.connections.prompts.len(target)}));
                }
                entries.sort_by(|a, b| a["session_id"].as_str().cmp(&b["session_id"].as_str()));
                ToolResult {
                    name: tc.name.clone(),
                    content: serde_json::json!({"sessions":entries}),
                    is_error: false,
                    id: tc.id.clone(),
                }
            }
            n if n == drift_tools::PROMPT_TOOL_NAME => {
                let Some(target) = tc.arguments["session_id"].as_str().filter(|s| !s.is_empty())
                else {
                    return err_result("session_id is required".into());
                };
                let Some(prompt) = tc.arguments["prompt"].as_str() else {
                    return err_result("prompt is required".into());
                };
                let notify = match tc.arguments.get("notify") {
                    None => true,
                    Some(v) => match v.as_bool() {
                        Some(v) => v,
                        None => return err_result("notify must be boolean".into()),
                    },
                };
                if target == session_id.0 {
                    return err_result(
                        "cannot prompt the current session; use schedule_wakeup".into(),
                    );
                }
                let depth = crate::agent_conn::session_depth(&session_id.0);
                if !Self::local_prompt_access(state, &session_id.0, target, depth)
                    || !state
                        .session_manager
                        .session_exists(&DriftSessionId(target.to_string()))
                        .await
                {
                    return err_result("session not found or not accessible".into());
                }
                // A synchronous cross-process wait may depend on this process;
                // peer-origin turns must not create new synchronous waits.
                if depth > 0 && !notify {
                    return err_result("peer-origin turns require notify=true".into());
                }
                let _wait = if notify {
                    None
                } else {
                    match state.connections.prompts.wait_edge(&session_id.0, target) {
                        Ok(edge) => Some(edge),
                        Err(e) => return err_result(e),
                    }
                };
                let (id, completion) = match Self::enqueue_message(
                    state.clone(),
                    DriftSessionId(target.to_string()),
                    prompt.to_string(),
                    format!("local:{}", session_id.0),
                    depth,
                    None,
                    Some(session_id.0.clone()),
                ) {
                    Ok(v) => v,
                    Err(e) => return err_result(e),
                };
                let content = if notify {
                    serde_json::json!({"status":"accepted","request_id":id,"session_id":target})
                } else {
                    match completion.await {
                        Ok(v) => v,
                        Err(_) => return err_result("queued turn failed".into()),
                    }
                };
                let is_error =
                    matches!(content["status"].as_str(), Some("failed" | "rejected" | "cancelled"));
                ToolResult { name: tc.name.clone(), content, is_error, id: tc.id.clone() }
            }
            n if n == drift_tools::AGENT_SESSION_TOOL_NAME => {
                match crate::agent_conn::agent_session(&tc.arguments).await {
                    Ok(content) => ToolResult {
                        name: tc.name.clone(),
                        content,
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(error) => err_result(error),
                }
            }
            n if n == drift_tools::AGENT_PROMPT_TOOL_NAME => {
                let depth = crate::agent_conn::session_depth(&session_id.0);
                match crate::agent_conn::agent_prompt(&tc.arguments, depth).await {
                    Ok(content) => {
                        let is_error = matches!(
                            content["status"].as_str(),
                            Some("failed" | "rejected" | "cancelled")
                        );
                        ToolResult { name: tc.name.clone(), content, is_error, id: tc.id.clone() }
                    }
                    Err(error) => err_result(error),
                }
            }
            n if n == drift_tools::AGENT_CLOSE_TOOL_NAME => {
                let key = tc.arguments.get("agent_key").and_then(|v| v.as_str()).unwrap_or("");
                match crate::agent_conn::close_peer(key).await {
                    Ok(content) => ToolResult {
                        name: tc.name.clone(),
                        content,
                        is_error: false,
                        id: tc.id.clone(),
                    },
                    Err(error) => err_result(error),
                }
            }
            _ => err_result(format!("not a special tool: {}", tc.name)),
        }
    }

    /// Parses and validates a `schedule_wakeup` tool-call argument object.
    /// Mirrors the schema in `drift_tools::schedule_wakeup_tool_schema`.
    ///
    /// Exactly one of `delay_seconds` or `wakeup_at` must be given:
    /// - `delay_seconds`: relative, clamped to `[60, 86400]` seconds (1
    ///   minute to 1 day) as before.
    /// - `wakeup_at`: an absolute RFC 3339 timestamp, at least 60 seconds in
    ///   the future (no upper bound — a reminder for next week is a valid
    ///   use case `delay_seconds`' 1-day cap couldn't express).
    fn parse_schedule_wakeup(args: &serde_json::Value) -> Result<ScheduledWakeup, String> {
        let raw_delay = args.get("delay_seconds").and_then(|v| v.as_f64());
        let raw_wakeup_at = args.get("wakeup_at").and_then(|v| v.as_str());

        let (delay_seconds, interval) = match (raw_delay, raw_wakeup_at) {
            (Some(_), Some(_)) => {
                return Err(
                    "provide exactly one of delay_seconds or wakeup_at, not both".to_string()
                );
            }
            (None, None) => {
                return Err("one of delay_seconds or wakeup_at is required".to_string());
            }
            (Some(delay_seconds), None) => {
                if !(60.0..=86400.0).contains(&delay_seconds) {
                    return Err(format!(
                        "delay_seconds must be between 60 and 86400, got {delay_seconds}"
                    ));
                }
                (delay_seconds, WakeupInterval::Delay)
            }
            (None, Some(raw)) => {
                let target = chrono::DateTime::parse_from_rfc3339(raw)
                    .map_err(|e| format!("wakeup_at must be a valid RFC 3339 timestamp: {e}"))?
                    .with_timezone(&chrono::Utc);
                let now = chrono::Utc::now();
                let until = target - now;
                if until < chrono::Duration::seconds(60) {
                    return Err(format!(
                        "wakeup_at must be at least 60 seconds in the future, got {raw} \
                         ({} seconds from now)",
                        until.num_seconds()
                    ));
                }
                (until.num_milliseconds() as f64 / 1000.0, WakeupInterval::FixedInterval(until))
            }
        };
        let reason = args
            .get("reason")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("reason is required and must be a non-empty string")?
            .to_string();
        let prompt = args
            .get("prompt")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("prompt is required and must be a non-empty string")?
            .to_string();
        let recurring = args.get("recurring").and_then(|v| v.as_bool()).unwrap_or(false);
        Ok(ScheduledWakeup {
            delay_seconds,
            reason,
            prompt,
            recurring,
            interval,
            shared_prompts: None,
        })
    }

    /// True when a `schedule_wakeup` re-entry should build a live permission
    /// prompter for its turn (in addition to already having a connected
    /// client) — i.e. exactly the condition under which the foreground
    /// `session/prompt` path builds one (see the prompter construction in
    /// `handle_prompt_request`). Extracted as a pure, unit-testable function
    /// so the gating logic is covered without needing a live ACP connection.
    fn wakeup_should_prompt(mode: crate::config::PermissionMode) -> bool {
        mode.wants_interactive_prompter()
    }

    /// The prompters for a turn nobody just started: a `schedule_wakeup`
    /// re-entry or a follow-up after a background task finishes.
    ///
    /// Such a turn used to bind to the oldest attached connection and ask it.
    /// Now it asks every connection of the session's owner, so the question is
    /// "is anyone who may answer attached?" rather than "is anyone attached?":
    /// a connection belonging to somebody else would only ever be refused.
    ///
    /// With nobody to ask there is no interactive prompter at all (not one
    /// that waits out the reconnect grace period for every permission gap), so
    /// an unattended turn behaves exactly as it did before: gaps deny at once.
    /// `plan` mode still gets a [`drift_tools::NullPermissionPrompter`] so its
    /// mutation block applies even with no client -- falling through to no
    /// prompter would route calls through the registry's static permission
    /// set, which has no concept of `plan_mode` and could let an explicitly
    /// allowed mutation through. It is never actually invoked in that mode
    /// (mutations deny outright, non-mutating gaps auto-allow).
    fn background_turn_prompters(
        state: &ServerState,
        session_id: &str,
        mode: crate::config::PermissionMode,
    ) -> TurnPrompters {
        if state.connections.has_approver(session_id) {
            if Self::wakeup_should_prompt(mode) {
                let approvals = state.connections.approvals().clone();
                return (
                    Some(Self::build_permission_prompter(
                        mode,
                        session_id.to_string(),
                        approvals.clone(),
                    )),
                    Some(Arc::new(crate::acp_permission::AcpUserPrompter::new(
                        session_id.to_string(),
                        approvals,
                    ))),
                );
            }
            return (None, None);
        }
        if mode.blocks_mutations() {
            return (Some(Arc::new(drift_tools::NullPermissionPrompter) as Arc<_>), None);
        }
        (None, None)
    }

    /// Builds the live [`drift_tools::PermissionPrompter`] for `session_id`
    /// over `connection`, wrapped in [`drift_tools::AutoApprovingPrompter`]
    /// when `mode` is `AutoApprove` -- the real `session/request_permission`
    /// is still sent to the client either way (so it can show/log the
    /// request), but under `AutoApprove` the tool call never waits for the
    /// client's actual answer. Shared by every prompter construction site
    /// (`handle_prompt_request`, `schedule_wakeup` re-entry, chat mode) so
    /// they can't drift out of sync on how `AutoApprove` is applied.
    fn build_permission_prompter(
        mode: crate::config::PermissionMode,
        session_id: String,
        approvals: crate::acp_permission::ApprovalBrokerHandle,
    ) -> Arc<dyn drift_tools::PermissionPrompter> {
        // Under `auto_approve` the call has already been allowed by the time
        // the prompt is shown, so it is only a notice: it must not be replayed
        // to a connection that attaches later (it would look like a pending
        // question about something that already ran) and must not keep the
        // turn waiting for a reader.
        let ask_mode = if mode.auto_approves() {
            drift_approval::AskMode::Informational
        } else {
            drift_approval::AskMode::Blocking
        };
        let base =
            crate::acp_permission::AcpPermissionPrompter::new(session_id, approvals, ask_mode);
        if mode.auto_approves() {
            Arc::new(drift_tools::AutoApprovingPrompter::new(Arc::new(base)))
        } else {
            Arc::new(base)
        }
    }

    /// Makes the session's history end with a user-role message, appending `reminder` as a user
    /// message when it ends with anything else (an assistant message, or nothing).
    ///
    /// Call it under the session's turn guard, immediately before asking the model: providers such
    /// as Anthropic's reject a request whose last message is an assistant message. A history
    /// already ending in a user message or a tool result is left alone. Returns whether a message
    /// was appended.
    async fn ensure_history_ends_with_user(
        state: &ServerState,
        session_id: &DriftSessionId,
        reminder: &str,
    ) -> AcpServerResult<bool> {
        let history = state.session_manager.get_messages(session_id).await?;
        match history.last() {
            Some(Message::User(_)) | Some(Message::Tool(_)) => Ok(false),
            _ => {
                state
                    .session_manager
                    .add_message(session_id, Message::User(reminder.to_string().into()))
                    .await?;
                Ok(true)
            }
        }
    }

    /// Launches a follow-up turn on `session_id` after a background
    /// completion (a `web_crawl`/`delegate` finishing) has already silently
    /// appended its summary to the session's own history -- without this,
    /// the model only ever sees that summary on the *next* turn a human (or
    /// another background completion) happens to trigger, which can be
    /// never if nobody prompts the session again. Reuses
    /// `spawn_scheduled_wakeup`'s exact safety pattern rather than firing a
    /// turn directly inline in the caller:
    ///
    /// - Waits for the session's turn guard (never preempts a turn already
    ///   in flight -- a background completion landing mid-conversation
    ///   should queue behind it, not fight the user for control).
    /// - Once the guard is free, checks whether a fresh `session/prompt`
    ///   is *already waiting* on it (registered its own cancel token) and,
    ///   if so, yields entirely -- the human's own prompt already
    ///   supersedes this follow-up, and the just-appended summary is still
    ///   right there in history for that turn to see.
    /// - Registers its own cancel token after FIFO admission, so an explicit
    ///   session/cancel can abort it like any other turn.
    ///
    /// `delay` staggers the very start of this call (typically zero, but see
    /// `spawn_delegate`'s multi-delegation stagger) -- purely a convenience
    /// so callers don't need their own separate `tokio::time::sleep` before
    /// calling this.
    pub(crate) fn spawn_followup_turn(
        state: ServerState,
        session_id: DriftSessionId,
        delay: Duration,
    ) {
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }

            let Ok(ticket) = state.connections.prompts.enqueue(&session_id.0, "background") else {
                tracing::warn!("session {} prompt queue full", session_id.0);
                return;
            };
            let turn_lock = state.session_manager.turn_guard(&session_id).await;
            let Some(turn_guard) = ticket.begin(turn_lock).await else {
                return;
            };
            if !crate::followup::claim(&state.session_manager, &session_id) {
                return;
            }

            let cancel_token = turn_guard.token();
            let registered = {
                let mut map = state.cancellations.lock().await;
                match map.get(&session_id.0) {
                    Some(_) => false,
                    None => {
                        map.insert(session_id.0.clone(), cancel_token.clone());
                        true
                    }
                }
            };
            if !registered {
                drop(turn_guard);
                tracing::info!(
                    "background completion follow-up: session {} has a prompt pending; \
                     yielding (the just-appended summary stays in history for that turn)",
                    session_id.0,
                );
                return;
            }

            // The report was appended BEFORE this task could take the turn guard, so a turn that
            // was already running may have finished in between and appended its own assistant
            // reply after it - a reply written without seeing the report. The history then ends in
            // an assistant message, which Anthropic rejects ("does not support assistant message
            // prefill"). The report still needs an answer, so rather than skip the turn, end the
            // history with a user message that points the model at it. Decided here, under the
            // guard, so nothing can land between this check and the model call.
            if let Err(e) =
                Self::ensure_history_ends_with_user(&state, &session_id, BACKGROUND_REPORT_REMINDER)
                    .await
            {
                tracing::warn!(
                    "background completion follow-up: could not prepare session {}: {}",
                    session_id.0,
                    e
                );
                remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token)
                    .await;
                drop(turn_guard);
                return;
            }

            let permission_mode = state.permissions.effective_mode(&session_id.0).await;
            let (prompter, user_prompter) =
                Self::background_turn_prompters(&state, &session_id.0, permission_mode);

            let turn = Self::run_tool_calling_loop(
                state.clone(),
                &session_id,
                None,
                None,
                prompter,
                user_prompter,
            );
            let result = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => None,
                r = turn => Some(r),
            };
            remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token).await;
            drop(turn_guard);

            let Some(result) = result else {
                tracing::info!(
                    "background completion follow-up: turn for session {} preempted by an \
                     incoming prompt",
                    session_id.0,
                );
                if let Err(e) = state.session_manager.save_messages(&session_id).await {
                    tracing::warn!(
                        "background completion follow-up: failed to save messages for session \
                         {}: {}",
                        session_id.0,
                        e
                    );
                }
                return;
            };

            let connections = state.connections.fanout(&session_id.0).await;
            let acp_session_id = SessionId::new(session_id.0.clone());
            match result {
                Ok(text) => {
                    let chunk = ContentChunk::new(create_text_content_block(text));
                    for connection in &connections {
                        let notification = SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(chunk.clone()),
                        );
                        let _ = connection.send_notification(notification);
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "background completion follow-up: turn for session {} failed: {}",
                        session_id.0,
                        e
                    );
                    for connection in &connections {
                        let notification = SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                create_text_content_block(format!(
                                    "(follow-up turn after background completion failed: {e})"
                                )),
                            )),
                        );
                        let _ = connection.send_notification(notification);
                    }
                }
            }
        });
    }

    /// Spawns the background task that actually makes `schedule_wakeup` work:
    /// sleeps for `req.delay_seconds`, then re-injects `req.prompt` as a new
    /// user turn in `session_id` and drives a fresh tool-calling loop over
    /// it — exactly as if the client had sent another `session/prompt`,
    /// including a live permission prompter under `PermissionMode::Ask` when
    /// the client is still connected (see the lookup just before the
    /// `run_tool_calling_loop` call below). Any resulting assistant text (or
    /// turn error) is pushed to the client via the connection remembered in
    /// `state.connections`; if the client has since disconnected (no entry,
    /// or the send fails), the result is logged and dropped rather than
    /// panicking or blocking forever.
    ///
    /// When `req.recurring` is true, a fresh wakeup with the same delay is
    /// scheduled again after this one fires, so the loop keeps ticking on
    /// its own without the model needing to call `schedule_wakeup` again.
    ///
    /// `registration` ties the wakeup to the session's background-task
    /// registry (the same table `/task` lists and `/task cancel` cancels):
    /// the caller (`execute_special_tool`) registers one task per
    /// `schedule_wakeup` call, and the registration is carried through every
    /// recurrence so the whole recurring chain is a single `/task` entry.
    /// Tripping its cancel token (via `/task cancel <id>`) interrupts the
    /// sleep or the in-flight turn and stops the chain from rescheduling.
    /// `None` (tests) skips all registry interaction.
    fn spawn_scheduled_wakeup(
        state: ServerState,
        session_id: DriftSessionId,
        req: ScheduledWakeup,
        registration: Option<WakeupTaskRegistration>,
    ) {
        tokio::spawn(async move {
            // Update the real next-fire target for the Web scheduler. Recurring
            // chains reuse this progress cell on each new sleep cycle.
            if let Some(reg) = &registration {
                let next_run_at = chrono::Utc::now()
                    + chrono::Duration::milliseconds((req.delay_seconds * 1000.0) as i64);
                *reg.progress.write().unwrap_or_else(|p| p.into_inner()) = Some(
                    serde_json::json!({
                        "next_run_at": next_run_at.to_rfc3339(),
                        "reason": req.reason,
                        "recurring": req.recurring,
                        "interval_seconds": if req.recurring { Some(req.delay_seconds) } else { None },
                    }),
                );
            }
            tracing::info!(
                "schedule_wakeup: sleeping {}s for session {} (reason: {})",
                req.delay_seconds,
                session_id.0,
                req.reason
            );
            let sleep = tokio::time::sleep(std::time::Duration::from_secs_f64(req.delay_seconds));
            match &registration {
                Some(reg) => {
                    tokio::select! {
                        _ = sleep => {}
                        _ = reg.cancel_token.cancelled() => {
                            tracing::info!(
                                "schedule_wakeup: task {} for session {} cancelled while \
                                 sleeping; wakeup dropped",
                                reg.task_id,
                                session_id.0,
                            );
                            return;
                        }
                    }
                }
                None => sleep.await,
            }

            // The timer has fired; do not show its old target while the turn
            // executes. The next recurring sleep will set a new target.
            if let Some(reg) = &registration {
                let mut progress = reg.progress.write().unwrap_or_else(|p| p.into_inner());
                if let Some(value) = progress.as_mut() {
                    value["next_run_at"] = serde_json::Value::Null;
                }
            }

            // Enter the same session queue as foreground turns. Inject the
            // wakeup prompt only after the preceding turn has finished.
            let Ok(ticket) = state.connections.prompts.enqueue(&session_id.0, "background") else {
                tracing::warn!("session {} prompt queue full", session_id.0);
                return;
            };
            let turn_lock = state.session_manager.turn_guard(&session_id).await;
            let Some(turn_guard) = ticket.begin(turn_lock).await else {
                return;
            };

            // Register a cancel token for this wakeup turn. Without one, a
            // wakeup turn is un-preemptible: an incoming `session/prompt`
            // (a fresh user message, or a subagent completion report
            // injected by an external gateway) finds no token to cancel and
            // blocks on the turn guard until the wakeup turn finishes on
            // its own -- which can be *never* if the model stalls inside
            // the turn (e.g. an `ask_user` awaiting an answer that never
            // comes because the very information the model is asking for is
            // the report stuck waiting behind this guard).
            //
            // Registration is a check-and-insert under one lock, never a
            // preempting cancel: a token already present here (while this
            // task holds the turn guard, so no turn is running) can only
            // belong to a `session/prompt` that registered and is now
            // waiting on the guard. That prompt is fresh user engagement --
            // the wakeup yields to it instead of racing it for the session.
            let cancel_token = turn_guard.token();
            let registered = {
                let mut map = state.cancellations.lock().await;
                match map.get(&session_id.0) {
                    Some(_) => false,
                    None => {
                        map.insert(session_id.0.clone(), cancel_token.clone());
                        true
                    }
                }
            };
            if !registered {
                drop(turn_guard);
                tracing::info!(
                    "schedule_wakeup: session {} has a prompt pending; yielding \
                     (wakeup prompt dropped{})",
                    session_id.0,
                    if req.recurring { ", recurring wakeup rescheduled" } else { "" }
                );
                if req.recurring {
                    if let Some(reg) = &registration
                        && reg.cancel_token.is_cancelled()
                    {
                        return;
                    }
                    // The sleep already completed (this is the yield-to-a-
                    // pending-prompt branch, reached after waking up), so a
                    // FixedInterval wakeup reschedules from *this* moment —
                    // same as the normal-completion path below.
                    let next = req.rescheduled();
                    Self::spawn_scheduled_wakeup(state, session_id, next, registration);
                } else {
                    Self::complete_wakeup_task(
                        &state,
                        &session_id,
                        registration.as_ref(),
                        drift_core::BackgroundTaskStatus::Cancelled,
                        "wakeup yielded to a pending prompt".to_string(),
                    )
                    .await;
                }
                return;
            }

            // `effective_prompt` (not `req.prompt`): a deduplicated recurring
            // chain injects the live union of every prompt merged into it,
            // read fresh at each firing so a merge that happened since the
            // last tick takes effect now.
            if let Err(e) = state
                .session_manager
                .add_message(&session_id, Message::User(req.effective_prompt().into()))
                .await
            {
                tracing::warn!(
                    "schedule_wakeup: failed to inject prompt for session {}: {}",
                    session_id.0,
                    e
                );
                remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token)
                    .await;
                Self::complete_wakeup_task(
                    &state,
                    &session_id,
                    registration.as_ref(),
                    drift_core::BackgroundTaskStatus::Failed,
                    format!("failed to inject wakeup prompt: {e}"),
                )
                .await;
                return;
            }

            // Look up the live connection *before* running the turn (not just
            // afterward for the result notification): under
            // `PermissionMode::Ask`, tool-call permission gaps need a real
            // prompter bound to an active connection to interactively resolve
            // via `session/request_permission`, exactly like a foreground
            // `session/prompt` turn (see the prompter construction in
            // `handle_prompt_request`). Passing `None` here would silently
            // fall back to the enforce-mode inline path and deny every gap
            // without ever asking. If the client has disconnected, there is
            // nothing to prompt against anyway — the loop proceeds without a
            // prompter (gaps deny, same fail-safe behavior as before).
            let wakeup_permission_mode = state.permissions.effective_mode(&session_id.0).await;
            let (prompter, user_prompter) =
                Self::background_turn_prompters(&state, &session_id.0, wakeup_permission_mode);

            // Race the wakeup turn against its cancel token, exactly like a
            // foreground prompt turn: a preempting `session/prompt` (fresh
            // user message or an externally injected report) cancels this
            // token and takes over the session as soon as the in-flight
            // future is dropped and the guard released below. A third branch
            // races `/task cancel`: like preemption it aborts the turn, but
            // it also stops a recurring chain from rescheduling (the whole
            // point of cancelling the task).
            enum WakeupTurnOutcome {
                Preempted,
                TaskCancelled,
                Finished(Result<String, AcpServerError>),
            }
            let turn = Self::run_tool_calling_loop(
                state.clone(),
                &session_id,
                None,
                None,
                prompter,
                user_prompter,
            );
            let outcome = match &registration {
                Some(reg) => {
                    tokio::select! {
                        biased;
                        _ = reg.cancel_token.cancelled() => WakeupTurnOutcome::TaskCancelled,
                        _ = cancel_token.cancelled() => WakeupTurnOutcome::Preempted,
                        r = turn => WakeupTurnOutcome::Finished(r),
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        _ = cancel_token.cancelled() => WakeupTurnOutcome::Preempted,
                        r = turn => WakeupTurnOutcome::Finished(r),
                    }
                }
            };
            // Guarded removal (see `remove_cancel_token_if_same`): a
            // preemptor's freshly inserted token must survive this cleanup.
            remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token).await;
            drop(turn_guard);

            let result = match outcome {
                WakeupTurnOutcome::Finished(r) => r,
                WakeupTurnOutcome::Preempted | WakeupTurnOutcome::TaskCancelled => {
                    let task_cancelled = matches!(outcome, WakeupTurnOutcome::TaskCancelled);
                    tracing::info!(
                        "schedule_wakeup: turn for session {} {}; wakeup result dropped",
                        session_id.0,
                        if task_cancelled {
                            "cancelled via /task cancel"
                        } else {
                            "aborted by explicit cancellation"
                        },
                    );
                    // Preserve history like a cancelled foreground turn does.
                    if let Err(e) = state.session_manager.save_messages(&session_id).await {
                        tracing::warn!(
                            "schedule_wakeup: failed to save messages for session {}: {}",
                            session_id.0,
                            e
                        );
                    }
                    Self::complete_wakeup_task(
                        &state,
                        &session_id,
                        registration.as_ref(),
                        drift_core::BackgroundTaskStatus::Cancelled,
                        if task_cancelled {
                            "cancelled via /task cancel".to_string()
                        } else {
                            "aborted by explicit cancellation".to_string()
                        },
                    )
                    .await;
                    return;
                }
            };

            let connections = state.connections.fanout(&session_id.0).await;
            if connections.is_empty() {
                tracing::warn!(
                    "schedule_wakeup: no live connection for session {}; \
                     dropping wakeup result",
                    session_id.0
                );
                Self::complete_wakeup_task(
                    &state,
                    &session_id,
                    registration.as_ref(),
                    drift_core::BackgroundTaskStatus::Failed,
                    "wakeup fired but the client had disconnected; result dropped".to_string(),
                )
                .await;
                return;
            }

            let acp_session_id = SessionId::new(session_id.0.clone());
            let task_summary = match &result {
                Ok(text) => {
                    let chunk = ContentChunk::new(create_text_content_block(text.clone()));
                    for connection in &connections {
                        let notification = SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(chunk.clone()),
                        );
                        if let Err(e) = connection.send_notification(notification) {
                            tracing::warn!(
                                "schedule_wakeup: failed to notify client for session {}: {}",
                                session_id.0,
                                e
                            );
                        }
                    }
                    format!("wakeup fired ({})", req.reason)
                }
                Err(e) => {
                    tracing::warn!(
                        "schedule_wakeup: turn for session {} failed: {}",
                        session_id.0,
                        e
                    );
                    for connection in &connections {
                        let notification = SessionNotification::new(
                            acp_session_id.clone(),
                            SessionUpdate::AgentMessageChunk(ContentChunk::new(
                                create_text_content_block(format!(
                                    "(scheduled wakeup failed: {e})"
                                )),
                            )),
                        );
                        let _ = connection.send_notification(notification);
                    }
                    format!("wakeup turn failed: {e}")
                }
            };

            if req.recurring {
                if let Some(reg) = &registration
                    && reg.cancel_token.is_cancelled()
                {
                    return;
                }
                // A recurring chain stays one `Running` /task entry across
                // firings; completing it here only to re-register would spam
                // the listing, so terminal status is recorded only when the
                // chain actually ends. `rescheduled()` recomputes
                // `delay_seconds` for a FixedInterval (wakeup_at) wakeup from
                // *this* fire time, keeping its cadence stable rather than
                // drifting later by however long the turn just took.
                let next = req.rescheduled();
                Self::spawn_scheduled_wakeup(state, session_id, next, registration);
            } else {
                let status = if result.is_ok() {
                    drift_core::BackgroundTaskStatus::Completed
                } else {
                    drift_core::BackgroundTaskStatus::Failed
                };
                Self::complete_wakeup_task(
                    &state,
                    &session_id,
                    registration.as_ref(),
                    status,
                    task_summary,
                )
                .await;
            }
        });
    }

    /// Marks a registered `schedule_wakeup` background task's terminal
    /// status; a no-op when the wakeup was spawned without a registration
    /// (tests) or the entry is already gone (e.g. removed by
    /// `/task cancel`, whose own removal wins over this late completion).
    ///
    /// Also deregisters the chain from [`ServerState::active_wakeups`]: this
    /// is the single terminal point for a wakeup chain (a recurring one only
    /// reaches here when it stops recurring), so a later
    /// `schedule_wakeup(recurring)` with the same interval starts a fresh
    /// chain rather than merging into a dead one.
    async fn complete_wakeup_task(
        state: &ServerState,
        session_id: &DriftSessionId,
        registration: Option<&WakeupTaskRegistration>,
        status: drift_core::BackgroundTaskStatus,
        summary: String,
    ) {
        let Some(reg) = registration else { return };
        {
            let mut active = state.active_wakeups.lock().await;
            if let Some(chains) = active.get_mut(&session_id.0) {
                chains.retain(|c| c.task_id != reg.task_id);
                if chains.is_empty() {
                    active.remove(&session_id.0);
                }
            }
        }
        state
            .session_manager
            .complete_background_task(session_id, &reg.task_id, status, Some(summary))
            .await;
    }

    /// Whether `result` is the placeholder the tool list gives the SDK for a call that asks to run
    /// in the background (see [`drift_tools::background::DEFERRED_NOTE`]). It is never a real
    /// result: the turn loop starts the task and answers the call itself.
    fn is_deferred_placeholder(result: &ToolResult) -> bool {
        let text = match &result.content {
            serde_json::Value::String(s) => s.as_str(),
            _ => return false,
        };
        text == drift_tools::background::DEFERRED_NOTE
    }

    /// Resolves the permissions a call needs, once, at launch, for a run that will go on without
    /// the user: asks in `ask` mode, allows everything in `bypass`, and otherwise leaves the
    /// decision to the registry's own policy when the task runs. `Err` carries the refusal the
    /// model is shown.
    async fn launch_permissions(
        state: &ServerState,
        session_id: &DriftSessionId,
        ask: Option<&AskResolution<'_>>,
        tc: &ToolCall,
    ) -> Result<Option<PermissionSet>, String> {
        if let Some(ask) = ask {
            let ctx = Self::make_session_context(state, session_id).await;
            let required = state.tool_registry.required_permissions(&tc.name, &tc.arguments, &ctx);
            let mut granted = PermissionSet::new();
            for perm in &required {
                let call = PromptedCall {
                    id: tc.id.clone(),
                    name: tc.name.clone(),
                    input: tc.arguments.clone(),
                };
                match drift_tools::resolve_permission_with_mode(
                    ask.base,
                    ask.overlay.as_ref(),
                    ask.prompter,
                    &call,
                    perm,
                    ask.plan_mode,
                )
                .await
                {
                    ResolvedPermission::Allow => granted.allow(perm.to_pattern_string()),
                    ResolvedPermission::Deny { reason, always } => {
                        return Err(permission_denied_message(&tc.name, reason.as_deref(), always));
                    }
                }
            }
            return Ok(Some(granted));
        }
        if state.permissions.effective_mode(&session_id.0).await.skips_permission_checks() {
            return Ok(Some(PermissionSet::from_allowed_patterns(["*"])));
        }
        Ok(None)
    }

    /// Starts a `shell_exec`, `script_exec` or `code_exec` call that asked for `background: true`
    /// as a task of the session: checks the limit and the permissions once, registers the task
    /// (so `/task` lists and cancels it), and returns at once with its id. The run's result is added
    /// to the conversation when it ends, by [`Self::spawn_background_exec`].
    async fn start_background_exec(
        state: &ServerState,
        session_id: &DriftSessionId,
        ask: Option<&AskResolution<'_>>,
        code: Option<&crate::code_exec::CallContext>,
        tc: &ToolCall,
    ) -> ToolResult {
        let err = |msg: String| ToolResult {
            name: tc.name.clone(),
            content: serde_json::json!({ "error": msg }),
            is_error: true,
            id: tc.id.clone(),
        };
        let running = state
            .session_manager
            .list_background_tasks(session_id)
            .await
            .iter()
            .filter(|t| t.status == drift_core::BackgroundTaskStatus::Running)
            .count();
        if let Some(reason) =
            crate::background_exec::refusal(running, state.config.resolved_max_background_tasks())
        {
            return err(reason);
        }
        let arguments = crate::background_exec::without_background_flag(&tc.arguments);
        // `code_exec` is not a registry tool, so there is nothing to look up for it; what it does
        // is checked call by call as it runs. The others are checked here, once.
        let permissions = if tc.name == drift_tools::CODE_EXEC_TOOL_NAME {
            None
        } else {
            let plain = ToolCall { arguments: arguments.clone(), ..tc.clone() };
            match Self::launch_permissions(state, session_id, ask, &plain).await {
                Ok(p) => p,
                Err(msg) => return err(msg),
            }
        };
        let script_ctx = if tc.name == drift_tools::CODE_EXEC_TOOL_NAME {
            let Some(code) = code else {
                return err("code_exec is not available here".to_string());
            };
            Some(code.clone())
        } else {
            None
        };

        let description = background_description(&tc.name, &arguments);
        let (task_id, cancel_token, _progress) =
            state.session_manager.register_background_task(session_id, &tc.name, description).await;
        Self::spawn_background_exec(
            state.clone(),
            session_id.clone(),
            tc.name.clone(),
            arguments,
            permissions,
            script_ctx,
            task_id.clone(),
            cancel_token,
        );
        ToolResult {
            name: tc.name.clone(),
            content: serde_json::json!({
                "status": "started",
                "task_id": task_id,
                "note": "Running in the background; use /task to see it or /task cancel to stop it. \
                         Its result is added to the conversation when it finishes."
            }),
            is_error: false,
            id: tc.id.clone(),
        }
    }

    /// Runs one background exec task to its end and reports it: the tool runs on the blocking pool
    /// (a cancel drops it, which stops the command or script through the cancel flag), the result
    /// is added to the conversation with the tail of its output, a follow-up turn is started, and
    /// every client watching the session is told.
    #[allow(clippy::too_many_arguments)]
    fn spawn_background_exec(
        state: ServerState,
        session_id: DriftSessionId,
        tool: String,
        arguments: serde_json::Value,
        permissions: Option<PermissionSet>,
        script_ctx: Option<crate::code_exec::CallContext>,
        task_id: String,
        cancel_token: tokio_util::sync::CancellationToken,
    ) {
        tokio::spawn(async move {
            let began = std::time::Instant::now();
            let timeout = background_timeout(&arguments);
            let run = Self::run_background_exec(
                &state,
                &session_id,
                &tool,
                arguments,
                permissions,
                script_ctx,
                timeout,
            );
            let outcome_and_output = tokio::select! {
                result = run => result,
                _ = cancel_token.cancelled() => {
                    (crate::background_exec::Outcome::Cancelled, String::new())
                }
            };
            let (outcome, output) = outcome_and_output;
            let seconds = began.elapsed().as_secs_f64();

            let output_path = Self::keep_full_output(&state, &session_id, &task_id, &output).await;
            let summary = crate::background_exec::report(
                &task_id,
                &tool,
                &outcome,
                seconds,
                &output,
                output_path.as_deref(),
            );
            let status = match &outcome {
                crate::background_exec::Outcome::Finished { .. } => {
                    drift_core::BackgroundTaskStatus::Completed
                }
                crate::background_exec::Outcome::Failed { .. } => {
                    drift_core::BackgroundTaskStatus::Failed
                }
                crate::background_exec::Outcome::Cancelled => {
                    drift_core::BackgroundTaskStatus::Cancelled
                }
            };
            state
                .session_manager
                .complete_background_task(&session_id, &task_id, status, Some(summary.clone()))
                .await;
            // A cancelled task was removed from the table by the cancel itself, and its caller
            // already knows: there is nothing to report.
            if matches!(outcome, crate::background_exec::Outcome::Cancelled) {
                return;
            }
            if let Err(e) = state
                .session_manager
                .add_background_report(
                    &session_id,
                    Message::User(format!("[background task {task_id}] {summary}").into()),
                )
                .await
            {
                tracing::warn!(
                    "{tool}: failed to append background task report for session {}: {}",
                    session_id.0,
                    e
                );
            } else {
                Self::spawn_followup_turn(state.clone(), session_id.clone(), Duration::ZERO);
            }
            for connection in state.connections.fanout(&session_id.0).await {
                let notification = SessionNotification::new(
                    SessionId::new(session_id.0.clone()),
                    SessionUpdate::AgentThoughtChunk(ContentChunk::new(create_text_content_block(
                        summary.clone(),
                    ))),
                );
                let _ = connection.send_notification(notification);
            }
        });
    }

    /// Runs the tool for a background task and returns how it ended and what it printed.
    async fn run_background_exec(
        state: &ServerState,
        session_id: &DriftSessionId,
        tool: &str,
        arguments: serde_json::Value,
        permissions: Option<PermissionSet>,
        script_ctx: Option<crate::code_exec::CallContext>,
        timeout: Duration,
    ) -> (crate::background_exec::Outcome, String) {
        use crate::background_exec::Outcome;
        if tool == drift_tools::CODE_EXEC_TOOL_NAME {
            let Some(ctx) = script_ctx else {
                return (Outcome::Failed { error: "no script context".into() }, String::new());
            };
            let source = arguments.get("source").and_then(|v| v.as_str()).unwrap_or_default();
            let names = Self::script_callable_tools(state).await;
            let ran = crate::code_exec::run_within(&ctx, source, &names, timeout).await;
            return match ran {
                Ok(out) => {
                    let detail = serde_json::json!({ "tool_calls": out.tool_calls });
                    let mut text = out.text;
                    if let Some(v) = out.value {
                        text.push_str(&format!("\nreturned: {v}"));
                    }
                    (Outcome::Finished { detail }, text)
                }
                Err(e) => (Outcome::Failed { error: e }, String::new()),
            };
        }
        let registry = Arc::clone(&state.tool_registry);
        let ctx = Self::make_session_context(state, session_id).await;
        let tool_name = tool.to_string();
        let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let _raise = drift_tools::cancel::RaiseOnDrop(abandoned.clone());
        let job = tokio::task::spawn_blocking(move || {
            let _scope = drift_tools::cancel::enter(abandoned);
            registry.execute_checked_with(&tool_name, &arguments, permissions.as_ref(), &ctx)
        });
        match job.await {
            Ok(Ok(value)) => {
                let output = background_output_text(&value);
                (Outcome::Finished { detail: value }, output)
            }
            Ok(Err(e)) => (Outcome::Failed { error: e.to_string() }, String::new()),
            Err(join) => {
                (Outcome::Failed { error: format!("task panicked: {join}") }, String::new())
            }
        }
    }

    /// Writes a run's full output to the session's outputs directory when it is longer than the
    /// report keeps, and returns the path. `None` when it all fits or could not be written.
    async fn keep_full_output(
        state: &ServerState,
        session_id: &DriftSessionId,
        task_id: &str,
        output: &str,
    ) -> Option<String> {
        if output.len() <= crate::background_exec::OUTPUT_TAIL_BYTES {
            return None;
        }
        let dir =
            state.session_manager.session_outputs_dir(session_id).await.unwrap_or_else(|| {
                std::env::temp_dir().join("drift").join("outputs").join(&session_id.0)
            });
        let path = dir.join(format!("{task_id}.txt"));
        match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, output)) {
            Ok(()) => Some(path.display().to_string()),
            Err(e) => {
                tracing::warn!("could not keep the full output of {task_id}: {e}");
                None
            }
        }
    }

    /// Spawns the background task that actually runs a `web_crawl` special
    /// tool call: the crawl runs on a blocking thread via the same
    /// permission-checked `execute_checked_with` path a synchronous tool call
    /// would have gone through. `effective_permissions` is the set already
    /// resolved by the caller (`execute_special_tool`) — via the same
    /// ask/session-overlay flow normal tool calls use in `PermissionMode::Ask`,
    /// or the static base policy otherwise — so this call is authorized
    /// against exactly what was granted, not re-derived from the static
    /// policy alone. Running just off the turn's critical path means it
    /// isn't subject to the per-tool timeout and doesn't block the client.
    ///
    /// Cancellation via `/task cancel` is best-effort, not mid-page:
    /// `tokio::select!` races the crawl's `JoinHandle` against
    /// `cancel_token.cancelled()`, so cancelling stops *waiting* for the
    /// crawl but does not interrupt whatever HTTP request or file write is
    /// already in progress inside the `spawn_blocking` closure — that
    /// closure keeps running to completion in the background (its result is
    /// simply discarded). Tighter cancellation (interrupting between pages)
    /// would require threading the `CancellationToken` into
    /// `WebCrawlTool::execute`'s loop itself; out of scope for this
    /// iteration.
    ///
    /// On completion (success, failure, or cancellation), the task's status
    /// is recorded via `complete_background_task`, a one-line summary is
    /// silently appended to the session's message history as a new
    /// `Message::User` (Option A: no automatic re-trigger of
    /// `run_tool_calling_loop` — the model sees the outcome on its next
    /// actual turn), and a lightweight `AgentThoughtChunk` notification is
    /// sent immediately over the live connection (if any) so a human
    /// watching the client UI sees completion in real time.
    ///
    /// `progress` is the [`drift_core::ProgressHandle`] returned alongside
    /// `task_id`/`cancel_token` by `register_background_task`: the write side
    /// of a shared `RwLock` cell, not a channel. It's wrapped in a plain
    /// closure and passed to `execute_checked_with_progress`, which the crawl
    /// (running synchronously on the blocking thread below) calls directly
    /// after each page to report live fetched/pending/failed/skipped counts
    /// -- `/task` reads the same cell to render them while the crawl is
    /// still running.
    fn spawn_web_crawl(
        state: ServerState,
        session_id: DriftSessionId,
        tool_args: serde_json::Value,
        effective_permissions: Option<PermissionSet>,
        task_id: String,
        cancel_token: tokio_util::sync::CancellationToken,
        progress: drift_core::ProgressHandle,
    ) {
        tokio::spawn(async move {
            let registry = Arc::clone(&state.tool_registry);
            let ctx = Self::make_session_context(&state, &session_id).await;

            let crawl_args = tool_args.clone();
            let crawl = tokio::task::spawn_blocking(move || {
                let report: &(dyn Fn(serde_json::Value) + Send + Sync) =
                    &|value| *progress.write().unwrap() = Some(value);
                registry.execute_checked_with_progress(
                    drift_tools::WEB_CRAWL_TOOL_NAME,
                    &crawl_args,
                    effective_permissions.as_ref(),
                    &ctx,
                    Some(report),
                )
            });

            let outcome: Result<serde_json::Value, String> = tokio::select! {
                result = crawl => match result {
                    Ok(Ok(value)) => Ok(value),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(join_err) => Err(format!("crawl task panicked: {join_err}")),
                },
                _ = cancel_token.cancelled() => Err("cancelled by /task cancel".to_string()),
            };

            let (status, summary) = match &outcome {
                Ok(value) => (
                    drift_core::BackgroundTaskStatus::Completed,
                    format!(
                        "web_crawl [{task_id}] finished: {} pages fetched, {} failed, {} skipped -> {}",
                        value.get("pages_fetched").cloned().unwrap_or_default(),
                        value.get("pages_failed").cloned().unwrap_or_default(),
                        value.get("pages_skipped").cloned().unwrap_or_default(),
                        value.get("destination").cloned().unwrap_or_default(),
                    ),
                ),
                Err(e) if e.starts_with("cancelled") => (
                    drift_core::BackgroundTaskStatus::Cancelled,
                    format!("web_crawl [{task_id}] cancelled."),
                ),
                Err(e) => (
                    drift_core::BackgroundTaskStatus::Failed,
                    format!("web_crawl [{task_id}] failed: {e}"),
                ),
            };

            state
                .session_manager
                .complete_background_task(&session_id, &task_id, status, Some(summary.clone()))
                .await;

            // Append the summary to history, then launch a follow-up turn
            // so the model actually sees and acts on it -- rather than only
            // silently recording it for whenever a human happens to prompt
            // the session next (see `spawn_followup_turn`'s doc for the
            // safety pattern: it waits for the turn guard and yields
            // entirely if a real prompt is already queued behind it).
            if let Err(e) = state
                .session_manager
                .add_background_report(
                    &session_id,
                    Message::User(format!("[background task {task_id}] {summary}").into()),
                )
                .await
            {
                tracing::warn!(
                    "web_crawl: failed to append background task summary for session {}: {}",
                    session_id.0,
                    e
                );
            } else {
                Self::spawn_followup_turn(state.clone(), session_id.clone(), Duration::ZERO);
            }

            // Lightweight, immediate notification for every client
            // currently watching this session — independent of
            // whether/when the model is next queried.
            for connection in state.connections.fanout(&session_id.0).await {
                let notification = SessionNotification::new(
                    SessionId::new(session_id.0.clone()),
                    SessionUpdate::AgentThoughtChunk(ContentChunk::new(create_text_content_block(
                        summary.clone(),
                    ))),
                );
                let _ = connection.send_notification(notification);
            }
        });
    }

    /// Runs a `delegate` tool call's persisted sub-session in the
    /// background: drives `run_tool_calling_loop` (the same machinery a
    /// top-level `session/prompt` turn uses) against `sub_id` to
    /// completion, then checks `mailbox_rx` for any user input forwarded
    /// while it was running (via `/delegate <id> [n] send <msg>`) -- a
    /// message there means "keep going", so it's appended to the
    /// sub-session and the loop runs again; an empty mailbox means the
    /// delegation is truly done. Each round's final text is pushed onto the
    /// delegation's own `queue` and forwarded immediately as a live
    /// notification to every client watching the parent session.
    /// Derives a small, increasing delay from a delegation id's own ordinal
    /// (`"1"` -> 0ms, `"2"` -> 300ms, `"3"` -> 600ms, ..., capped at 2s) so
    /// several delegations started in quick succession don't all send their
    /// first request to the same provider within milliseconds of each
    /// other. The id is 1-based and monotonic per parent session (see
    /// [`drift_core::SessionManager::allocate_delegation_id`]), so this
    /// naturally spaces out a burst without needing any shared counter or
    /// lock of its own -- purely a function of the id already assigned.
    /// Parses defensively: an id that isn't a bare number (e.g. in a future
    /// format change) falls back to no delay rather than panicking.
    fn delegation_stagger_delay(deleg_id: &str) -> Duration {
        let ordinal = deleg_id.parse::<u64>().unwrap_or(1);
        let steps = ordinal.saturating_sub(1);
        Duration::from_millis((steps.saturating_mul(300)).min(2000))
    }

    fn spawn_delegate(
        state: ServerState,
        parent_session_id: DriftSessionId,
        sub_id: DriftSessionId,
        deleg_id: String,
        cancel_token: tokio_util::sync::CancellationToken,
        mut mailbox_rx: tokio::sync::mpsc::UnboundedReceiver<Message>,
        queue: drift_core::delegation::DelegationQueue,
    ) {
        tokio::spawn(async move {
            // Stagger each delegation's very first generation by its own
            // ordinal: several delegations started back-to-back (e.g. two
            // `delegate` tool calls in the same turn, or the model firing
            // one right after another) otherwise send their first HTTP
            // requests to the same OAuth-backed provider within
            // milliseconds of each other -- observed in practice to
            // trigger an immediate HTTP 429 even though the account isn't
            // meaningfully saturated overall (see `deleg_id`'s own
            // diagnostic logs in `anthropic_native.rs`). Only the first
            // round is staggered; later rounds are already naturally
            // paced by the previous round's own duration plus the mailbox
            // check, so no further delay is added there.
            tokio::time::sleep(Self::delegation_stagger_delay(&deleg_id)).await;

            // A delegation has no live ACP connection to interactively
            // prompt on -- it runs fully in the background -- so its
            // permission mode (set as an override on `sub_id` by the
            // `delegate` special-tool handler; `ask` already downgraded to
            // `auto_approve` there, since there is no client to prompt)
            // needs a prompter that can't actually notify anyone.
            // `AutoApprovingNullPrompter` allows every gap immediately
            // (matching `auto_approve`'s allow-by-default guarantee);
            // `NullPermissionPrompter` denies every gap (preserving
            // `plan`'s deny-mutations guarantee, and `enforce`'s implicit
            // deny for anything the static permission set doesn't already
            // cover). `bypass` needs no prompter at all -- it skips
            // permission classification entirely before ever reaching one.
            let delegation_mode = state.permissions.effective_mode(&sub_id.0).await;
            let delegation_prompter: Option<Arc<dyn drift_tools::PermissionPrompter>> =
                if delegation_mode.skips_permission_checks() {
                    None
                } else if delegation_mode.auto_approves() {
                    Some(Arc::new(drift_tools::AutoApprovingNullPrompter))
                } else if delegation_mode.wants_interactive_prompter() {
                    Some(Arc::new(drift_tools::NullPermissionPrompter))
                } else {
                    None
                };

            let (final_status, final_summary) = loop {
                let turn_result = tokio::select! {
                    result = Self::run_tool_calling_loop(
                        state.clone(),
                        &sub_id,
                        None,
                        None,
                        delegation_prompter.clone(),
                        None,
                    ) => result,
                    _ = cancel_token.cancelled() => {
                        break (
                            drift_core::BackgroundTaskStatus::Cancelled,
                            format!("delegate [{deleg_id}] cancelled."),
                        );
                    }
                };

                let rendered = match &turn_result {
                    Ok(text) => format!("delegate [{deleg_id}]: {text}"),
                    Err(e) => format!("delegate [{deleg_id}] failed: {e}"),
                };
                drift_core::delegation::push_to_delegation_queue(&queue, rendered.clone()).await;
                // Lightweight, immediate per-round notification for every
                // client watching the parent session -- unconditional now
                // that there is no more "focus"/attach state to dedupe
                // against (every `/delegate <id> ...` interaction is a
                // single, self-contained invocation; see `DelegateCommand::
                // Show`'s doc).
                for connection in state.connections.fanout(&parent_session_id.0).await {
                    let notification = SessionNotification::new(
                        SessionId::new(parent_session_id.0.clone()),
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            create_text_content_block(rendered.clone()),
                        )),
                    );
                    let _ = connection.send_notification(notification);
                }

                if let Err(e) = turn_result {
                    break (
                        drift_core::BackgroundTaskStatus::Failed,
                        format!("delegate [{deleg_id}] failed: {e}"),
                    );
                }

                match mailbox_rx.try_recv() {
                    Ok(followup) => {
                        if let Err(e) = state.session_manager.add_message(&sub_id, followup).await {
                            tracing::warn!(
                                "delegate [{deleg_id}]: failed to append forwarded message: {}",
                                e
                            );
                            break (
                                drift_core::BackgroundTaskStatus::Failed,
                                format!(
                                    "delegate [{deleg_id}] failed to receive forwarded message: {e}"
                                ),
                            );
                        }
                        continue;
                    }
                    Err(_) => {
                        // `rendered` (this round's actual final text, already
                        // pushed onto `queue` above) is the real completion
                        // summary -- NOT a generic placeholder. `result_summary`
                        // is the durable record of what a delegation actually
                        // produced (see `complete_delegation` below); a
                        // placeholder like "delegate [1] finished." here
                        // would leave `result_summary` useless for anything
                        // wanting to know the delegation's real answer (e.g.
                        // the `delegation_check` tool's own `summary` field).
                        break (drift_core::BackgroundTaskStatus::Completed, rendered);
                    }
                }
            };

            state
                .session_manager
                .complete_delegation(
                    &parent_session_id,
                    &deleg_id,
                    final_status,
                    Some(final_summary.clone()),
                )
                .await;

            // Feed the delegation's own conclusion back into the *parent*
            // session's own history, mirroring `spawn_web_crawl`'s "Option
            // A: silently append, no LLM re-trigger" -- without this, the
            // parent's next turn (or, if nobody prompts it again, forever)
            // has no way to learn a delegation it started ever finished
            // except by a human explicitly running `/delegate <id>` or the
            // model explicitly calling `delegation_check`. Skipped for a
            // `Cancelled` delegation: `cancel_delegation` is always a
            // deliberate foreground action (either `/delegate <id> [n]
            // cancel` or a `delegation_check` cancellation), so the
            // canceller already knows the outcome without a redundant
            // history entry.
            if final_status != drift_core::BackgroundTaskStatus::Cancelled {
                if let Err(e) = state
                    .session_manager
                    .add_background_report(
                        &parent_session_id,
                        Message::User(final_summary.clone().into()),
                    )
                    .await
                {
                    tracing::warn!(
                        "delegate [{deleg_id}]: failed to append completion summary to parent \
                         session {}: {}",
                        parent_session_id.0,
                        e
                    );
                } else {
                    // Launch a follow-up turn so the parent session's model
                    // actually sees and acts on the delegation's report,
                    // rather than only recording it for whenever a human
                    // happens to prompt the parent session next (see
                    // `spawn_followup_turn`'s doc for the safety pattern:
                    // it waits for the turn guard and yields entirely if a
                    // real prompt is already queued behind it).
                    Self::spawn_followup_turn(
                        state.clone(),
                        parent_session_id.clone(),
                        Duration::ZERO,
                    );
                }

                // Lightweight, immediate notification for every client
                // watching the parent session -- mirrors `spawn_web_crawl`'s
                // own unconditional notify. This duplicates the last
                // per-round notification's text when the turn's own final
                // round already reported the same conclusion, which is an
                // acceptable, harmless overlap (a human watching sees the
                // outcome stated twice rather than not at all).
                for connection in state.connections.fanout(&parent_session_id.0).await {
                    let notification = SessionNotification::new(
                        SessionId::new(parent_session_id.0.clone()),
                        SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                            create_text_content_block(final_summary.clone()),
                        )),
                    );
                    let _ = connection.send_notification(notification);
                }
            }
        });
    }

    /// Executes tool calls with timeout protection and returns results, in
    /// input order. When `ask` is `Some`, each call's required permissions are
    /// resolved first (sequentially, one prompt at a time); authorized calls
    /// run via `execute_checked_with` with an effective set that allows exactly
    /// the resolved permissions, and denied calls become permission-error
    /// results without executing. When `ask` is `None`, behavior is identical
    /// to the historical path (`execute_checked`). Only used by tests — all
    /// production call sites route through [`Self::execute_tool_calls_with_mcp`].
    #[cfg(test)]
    async fn execute_tool_calls(
        registry: &Arc<ToolRegistry>,
        tool_calls: &[ToolCall],
        ask: Option<&AskResolution<'_>>,
        session_context: SessionContext,
    ) -> Vec<ToolResult> {
        // 1s rather than the real default (30s, or whatever `tool_timeout_seconds`
        // configures): this test-only wrapper is also used by the hang/timeout
        // test, which needs the timeout to fire quickly.
        Self::execute_tool_calls_inner(
            registry,
            None,
            tool_calls,
            ask,
            false,
            None,
            session_context,
            None,
            Duration::from_secs(1),
            None,
        )
        .await
    }

    /// Builds a [`SessionContext`] from server state and a session id.
    ///
    /// `cwd` prefers the session's OWN working directory (`Session.cwd`,
    /// set exactly once at `session/new` -- see that field's doc comment)
    /// so two sessions coexisting in this one resident process can each
    /// operate on a different directory. A session that never received an
    /// explicit cwd (created before this existed, or a workflow/test
    /// session) falls back to the process-global
    /// `std::env::current_dir()`, preserving the old single-directory
    /// behavior exactly.
    pub(crate) async fn make_session_context(
        state: &ServerState,
        session_id: &DriftSessionId,
    ) -> SessionContext {
        let session_dir = state
            .session_manager
            .session_log_path(session_id)
            .await
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let session_cwd =
            state.session_manager.session_brief(session_id).await.ok().and_then(|s| s.cwd);
        let cwd = session_cwd.unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        });
        SessionContext {
            session_id: session_id.clone(),
            session_dir,
            cwd,
            session_manager: Some(state.session_manager.clone()),
            path_override: state.resolved_path.clone(),
        }
    }

    /// Resolves the provider `session_id` should actually generate with:
    /// its own `_cc.leafai/provider/set` override (see [`ProviderOverrides`]) if one
    /// was installed, otherwise the server's startup default
    /// (`state.provider`). Every text-generation call site must resolve
    /// through this rather than reading `state.provider` directly, so a
    /// `_cc.leafai/provider/set` for one session never affects any other session's
    /// generations.
    pub(crate) async fn effective_provider(
        state: &ServerState,
        session_id: &DriftSessionId,
    ) -> Arc<Mutex<dyn TextGenerator>> {
        match state.provider_overrides.lock().await.get(&session_id.0) {
            Some(over) => over.provider.clone(),
            None => state.provider.clone(),
        }
    }

    /// The per-turn model-call ceiling of `session_id`'s currently effective provider, resolved
    /// like [`Self::effective_provider`]: a `_cc.leafai/provider/set` or `delegate` override wins.
    pub(crate) async fn effective_max_generations_per_turn(
        state: &ServerState,
        session_id: &DriftSessionId,
    ) -> Option<u32> {
        match state.provider_overrides.lock().await.get(&session_id.0) {
            Some(over) => over.max_generations_per_turn,
            None => state.max_generations_per_turn,
        }
    }

    /// Resolves whether `session_id`'s CURRENTLY EFFECTIVE provider requires
    /// the `reasoning_content` field on replayed assistant messages (see
    /// [`SessionProviderOverride::requires_reasoning_content`]'s doc for why
    /// this can't just be [`ServerState::requires_reasoning_content_field`]
    /// unconditionally): a session's own override, if one was installed via
    /// `_cc.leafai/provider/set` or the `delegate` tool's `provider` argument, wins;
    /// otherwise falls back to the server's startup default, exactly
    /// mirroring [`Self::effective_provider`]'s own resolution order.
    pub(crate) async fn effective_requires_reasoning_content(
        state: &ServerState,
        session_id: &DriftSessionId,
    ) -> bool {
        match state.provider_overrides.lock().await.get(&session_id.0) {
            Some(over) => over.requires_reasoning_content,
            None => state.requires_reasoning_content_field,
        }
    }

    /// Like [`Self::execute_tool_calls`], but calls whose names are absent
    /// from the registry and carry the MCP `server__tool` namespace are
    /// executed through the MCP client manager instead of failing with
    /// "Tool not found". Used by the workflow agent-turn loop, which exposes
    /// MCP tools to the model via [`Self::build_llm_tool_list`].
    ///
    /// `default_timeout` is the per-call wall-clock budget applied when a
    /// call doesn't request a longer one of its own -- see
    /// [`Self::execute_tool_calls_inner`]'s doc for how a call's own
    /// `timeout_secs`-shaped argument can extend it.
    ///
    /// `bypass` must reflect the *session's* actually-effective permission
    /// mode ([`crate::config::PermissionMode::skips_permission_checks`]),
    /// not just the server-wide configured default -- passed through to
    /// [`Self::execute_tool_calls_inner`]'s registry-static fallback path
    /// (taken whenever `ask` is `None`, which is always true outside
    /// `wants_interactive_prompter` modes, i.e. `Enforce` and `Bypass`
    /// alike) so a session switched to `bypass` via `session/set_mode`
    /// genuinely skips checks here, instead of still being enforced against
    /// the registry's static, process-startup-time policy.
    #[allow(clippy::too_many_arguments)]
    async fn execute_tool_calls_with_mcp(
        registry: &Arc<ToolRegistry>,
        mcp: &Arc<dyn McpClientProvider + Send + Sync>,
        tool_calls: &[ToolCall],
        ask: Option<&AskResolution<'_>>,
        bypass: bool,
        spill: Option<&ToolResultSpill>,
        session_context: SessionContext,
        default_timeout: Duration,
        client_invoker: Option<Arc<dyn drift_tools::ClientToolInvoker>>,
    ) -> Vec<ToolResult> {
        Self::execute_tool_calls_inner(
            registry,
            Some(mcp),
            tool_calls,
            ask,
            bypass,
            spill,
            session_context,
            None,
            default_timeout,
            client_invoker,
        )
        .await
    }

    /// Like [`Self::execute_tool_calls_with_mcp`], additionally running
    /// `PreToolUse`/`PostToolUse` command hooks around each call when
    /// `hooks` configures any for the matching tool name. Used by the main
    /// ACP prompt-turn loop; the workflow agent-turn loop and tests use the
    /// hookless wrappers above. See [`Self::execute_tool_calls_with_mcp`]'s
    /// doc for what `bypass` means.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn execute_tool_calls_with_hooks(
        registry: &Arc<ToolRegistry>,
        mcp: &Arc<dyn McpClientProvider + Send + Sync>,
        tool_calls: &[ToolCall],
        ask: Option<&AskResolution<'_>>,
        bypass: bool,
        spill: Option<&ToolResultSpill>,
        session_context: SessionContext,
        hooks: &drift_tools::hooks_config::HooksConfig,
        default_timeout: Duration,
        client_invoker: Option<Arc<dyn drift_tools::ClientToolInvoker>>,
    ) -> Vec<ToolResult> {
        Self::execute_tool_calls_inner(
            registry,
            Some(mcp),
            tool_calls,
            ask,
            bypass,
            spill,
            session_context,
            Some(hooks),
            default_timeout,
            client_invoker,
        )
        .await
    }

    /// Wall-clock budget applied to a single tool/MCP call: the call's own
    /// explicitly-requested `timeout_secs` argument takes priority over
    /// `default_timeout` in *either* direction -- longer or shorter -- and
    /// `default_timeout` only applies when the call doesn't specify one at
    /// all.
    ///
    /// Previously this took `max(default_timeout, requested)`, which meant
    /// a caller explicitly asking for a *shorter* timeout than the outer
    /// default (e.g. an agent requesting `timeout_secs: 15` against a 30s
    /// default) had its request silently overridden back up to 30s -- the
    /// opposite of what an explicit per-call timeout is for. The caller's
    /// own request must win outright: it is honored as given, whether
    /// that's shorter (so a call meant to fail fast still does) or longer
    /// (so e.g. `shell_exec`'s own `timeout_secs`, default 120s, is never
    /// truncated by a shorter outer default). Tools with no such argument
    /// (most built-ins, all MCP tools) are unaffected and simply get
    /// `default_timeout`.
    fn effective_tool_timeout(
        default_timeout: Duration,
        tool_args: &serde_json::Value,
    ) -> Duration {
        match tool_args.get("timeout_secs").and_then(|v| v.as_u64()) {
            Some(requested) => Duration::from_secs(requested),
            None => default_timeout,
        }
    }

    /// Resolves a registry-miss tool name to the client-side wire method it
    /// invokes, or `None` when the name isn't a client tool. Canonical
    /// catalog names map to their spec methods; `_`-prefixed names are
    /// extension methods invoked verbatim (ACP's extension namespace, which
    /// no built-in or MCP tool name uses).
    fn client_tool_wire_method(name: &str) -> Option<String> {
        if let Some(tool) = drift_tools::canonical_client_tool(name) {
            return Some(tool.wire_method.to_string());
        }
        if name.starts_with('_') {
            return Some(name.to_string());
        }
        None
    }

    /// `bypass` (see [`Self::execute_tool_calls_with_mcp`]'s doc) governs the
    /// registry-static fallback path taken when `ask` is `None`: `true`
    /// authorizes every call against an explicit allow-everything set rather
    /// than falling through to the registry's own static policy, so a
    /// session whose effective mode is `Bypass` is never denied by a stale
    /// process-startup-time policy that doesn't know about a later
    /// `session/set_mode` switch.
    #[allow(clippy::too_many_arguments)]
    async fn execute_tool_calls_inner(
        registry: &Arc<ToolRegistry>,
        mcp: Option<&Arc<dyn McpClientProvider + Send + Sync>>,
        tool_calls: &[ToolCall],
        ask: Option<&AskResolution<'_>>,
        bypass: bool,
        spill: Option<&ToolResultSpill>,
        session_context: SessionContext,
        hooks: Option<&drift_tools::hooks_config::HooksConfig>,
        default_timeout: Duration,
        client_invoker: Option<Arc<dyn drift_tools::ClientToolInvoker>>,
    ) -> Vec<ToolResult> {
        // Phase 1: authorization plan, in input order. `PreToolUse` hooks run
        // first (a hook `deny` takes priority over the ask-mode prompt -- the
        // model never even sees a permission prompt for a call a hook has
        // already vetoed) and can also override the call's arguments before
        // execution via `updated_input`.
        // `Run(None)` -> execute_checked (registry policy); `Run(Some(eff))` ->
        // execute_checked_with(Some(eff)); `Denied(result)` -> do not execute.
        enum Plan {
            Run(Option<PermissionSet>),
            Denied(ToolResult),
        }

        let mut plan: Vec<Plan> = Vec::with_capacity(tool_calls.len());
        // Effective arguments per call, after any `PreToolUse` `updated_input`
        // override. Populated in the same loop as `plan`, indexed identically.
        let mut effective_args: Vec<serde_json::Value> = Vec::with_capacity(tool_calls.len());
        for tool_call in tool_calls {
            let mut args = tool_call.arguments.clone();

            if let Some(hooks) = hooks {
                let pre_outcome = drift_tools::hooks_engine::run_hooks_with_path(
                    hooks,
                    HookEvent::PreToolUse,
                    &tool_call.name,
                    &pre_tool_use_input(&session_context, &tool_call.name, &args, &tool_call.id),
                    session_context.path_override.as_deref(),
                )
                .await;
                match pre_outcome.decision {
                    HookDecision::Deny { reason } => {
                        effective_args.push(args);
                        plan.push(Plan::Denied(ToolResult {
                            name: tool_call.name.clone(),
                            content: serde_json::json!({ "error": hook_denied_message(&tool_call.name, &reason) }),
                            is_error: true,
                            id: tool_call.id.clone(),
                        }));
                        continue;
                    }
                    HookDecision::Ask { .. } | HookDecision::Allow { .. } | HookDecision::None => {
                        if let Some(updated) = pre_outcome.updated_input {
                            args = updated;
                        }
                    }
                }
            }
            effective_args.push(args.clone());

            match ask {
                None if bypass => {
                    // Explicit allow-everything check_set, not `None`
                    // (which would fall through to the registry's own
                    // static policy) -- see this function's doc for why
                    // that policy can be stale relative to the session's
                    // actual `session/set_mode`-effective mode.
                    plan.push(Plan::Run(Some(PermissionSet::from_allowed_patterns(["*"]))));
                }
                None => plan.push(Plan::Run(None)),
                Some(ask) => {
                    let call = PromptedCall {
                        id: tool_call.id.clone(),
                        name: tool_call.name.clone(),
                        input: args.clone(),
                    };
                    let required =
                        registry.required_permissions(&tool_call.name, &args, &session_context);
                    let mut eff = PermissionSet::new();
                    let mut authorized = true;
                    let mut deny_reason: Option<String> = None;
                    let mut deny_always = false;
                    for perm in &required {
                        match drift_tools::resolve_permission_with_mode(
                            ask.base,
                            ask.overlay.as_ref(),
                            ask.prompter,
                            &call,
                            perm,
                            ask.plan_mode,
                        )
                        .await
                        {
                            ResolvedPermission::Allow => eff.allow(perm.to_pattern_string()),
                            ResolvedPermission::Deny { reason, always } => {
                                authorized = false;
                                deny_reason = reason;
                                deny_always = always;
                                break;
                            }
                        }
                    }
                    if authorized {
                        plan.push(Plan::Run(Some(eff)));
                    } else {
                        plan.push(Plan::Denied(ToolResult {
                            name: tool_call.name.clone(),
                            content: serde_json::json!({
                                "error": permission_denied_message(
                                    &tool_call.name,
                                    deny_reason.as_deref(),
                                    deny_always,
                                )
                            }),
                            is_error: true,
                            id: tool_call.id.clone(),
                        }));
                    }
                }
            }
        }

        // Phase 2: execute authorized calls in parallel; denied calls pass
        // through. Indices keep input order on reassembly.
        let mut handles = Vec::new();
        let mut abort_handles: Vec<tokio::task::AbortHandle> = Vec::new();
        let mut denied: Vec<(usize, ToolResult)> = Vec::new();
        for (idx, (tool_call, entry)) in tool_calls.iter().zip(plan).enumerate() {
            let eff = match entry {
                Plan::Denied(result) => {
                    denied.push((idx, result));
                    continue;
                }
                Plan::Run(eff) => eff,
            };
            let registry_arc = Arc::clone(registry);
            let mcp_opt = mcp.cloned();
            let tool_name = tool_call.name.clone();
            let tool_args = effective_args[idx].clone();
            let tool_id = tool_call.id.clone();
            let session_ctx = session_context.clone();
            let hooks_owned = hooks.cloned();
            let call_timeout = Self::effective_tool_timeout(default_timeout, &tool_args);
            let client_invoker_opt = client_invoker.clone();

            let handle = tokio::spawn(async move {
                let tool_name_inner = tool_name.clone();
                let tool_id_inner = tool_id.clone();

                // Client-side tools (canonical fs_*/terminal_* names or the
                // `_` extension namespace) execute on the connected ACP
                // client via the invoker, never on the agent host. Consulted
                // only on a registry miss -- built-in tools always win a
                // name collision -- mirroring the MCP routing rule below.
                let client_route = if registry_arc.get(&tool_name_inner).is_none() {
                    Self::client_tool_wire_method(&tool_name_inner).zip(client_invoker_opt)
                } else {
                    None
                };

                // MCP tools (`server__tool`) live outside the registry: when an
                // MCP client manager is available, route them there instead of
                // failing with "Tool not found".
                let tool_result = if let Some((wire_method, invoker)) = client_route {
                    let result = tokio::time::timeout(
                        call_timeout,
                        invoker.invoke(&wire_method, tool_args.clone()),
                    )
                    .await;
                    match result {
                        Ok(Ok(content)) => ToolResult {
                            name: tool_name_inner.clone(),
                            content,
                            is_error: false,
                            id: tool_id_inner.clone(),
                        },
                        Ok(Err(e)) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": e }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                        Err(_timeout) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": format!("Client-side tool call timed out after {} seconds", call_timeout.as_secs()) }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                    }
                } else if let Some(mcp) = mcp_opt.filter(|_| {
                    registry_arc.get(&tool_name_inner).is_none() && tool_name_inner.contains("__")
                }) {
                    let mcp_result = tokio::time::timeout(
                        call_timeout,
                        mcp.execute_tool(&tool_name_inner, tool_args.clone()),
                    )
                    .await;
                    match mcp_result {
                        Ok(Ok(content)) => ToolResult {
                            name: tool_name_inner.clone(),
                            content,
                            is_error: false,
                            id: tool_id_inner.clone(),
                        },
                        Ok(Err(e)) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": e.to_string() }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                        Err(_timeout) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": format!("Tool execution timed out after {} seconds", call_timeout.as_secs()) }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                    }
                } else {
                    let registry_for_blocking = Arc::clone(&registry_arc);
                    let tool_name_blocking = tool_name_inner.clone();
                    let tool_id_blocking = tool_id_inner.clone();
                    let tool_args_blocking = tool_args.clone();
                    let session_ctx_blocking = session_ctx.clone();
                    // Raised when this future is dropped (the turn was cancelled) or abandoned
                    // (the call timed out): a blocking tool that polls it stops instead of finishing
                    // work nobody is waiting for.
                    let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
                    let _raise_on_drop = drift_tools::cancel::RaiseOnDrop(abandoned.clone());
                    let result = tokio::time::timeout(
                        call_timeout,
                        tokio::task::spawn_blocking(move || {
                            let _cancel_scope = drift_tools::cancel::enter(abandoned);
                            if registry_for_blocking.get(&tool_name_blocking).is_none() {
                                return ToolResult {
                                    name: tool_name_blocking.clone(),
                                    content: serde_json::json!({ "error": format!("Tool not found: {}", tool_name_blocking) }),
                                    is_error: true,
                                    id: tool_id_blocking.clone(),
                                };
                            }
                            match registry_for_blocking.execute_checked_with(&tool_name_blocking, &tool_args_blocking, eff.as_ref(), &session_ctx_blocking) {
                                Ok(content) => ToolResult {
                                    name: tool_name_blocking.clone(),
                                    content,
                                    is_error: false,
                                    id: tool_id_blocking.clone(),
                                },
                                Err(e) => ToolResult {
                                    name: tool_name_blocking.clone(),
                                    content: serde_json::json!({ "error": e.to_string() }),
                                    is_error: true,
                                    id: tool_id_blocking.clone(),
                                },
                            }
                        }),
                    )
                    .await;

                    match result {
                        Ok(Ok(tool_result)) => tool_result,
                        Ok(Err(join_error)) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": format!("Tool execution panicked: {}", join_error) }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                        Err(_timeout) => ToolResult {
                            name: tool_name_inner.clone(),
                            content: serde_json::json!({ "error": format!("Tool execution timed out after {} seconds", call_timeout.as_secs()) }),
                            is_error: true,
                            id: tool_id_inner.clone(),
                        },
                    }
                };

                match &hooks_owned {
                    Some(hooks) => {
                        run_post_tool_use_hook(hooks, &session_ctx, &tool_args, tool_result).await
                    }
                    None => tool_result,
                }
            });
            abort_handles.push(handle.abort_handle());
            handles.push((idx, tool_call.name.clone(), tool_call.id.clone(), handle));
        }
        // From here until every call has answered, cancelling this future aborts them all.
        let _abort_on_drop = AbortOnDrop(abort_handles);

        let mut indexed: Vec<(usize, ToolResult)> = denied;
        for (idx, name, id, handle) in handles {
            let result = match handle.await {
                Ok(tool_result) => tool_result,
                Err(join_error) => ToolResult {
                    name,
                    content: serde_json::json!({ "error": format!("Tool task failed: {}", join_error) }),
                    is_error: true,
                    id,
                },
            };
            indexed.push((idx, result));
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        indexed
            .into_iter()
            .map(|(_, r)| match spill {
                Some(spill) => spill.apply(r),
                None => r,
            })
            .collect()
    }

    /// Builds the assistant-turn messages for a response that requested tools.
    ///
    /// Strict providers (Anthropic, OpenAI) require every `tool_result` to be
    /// preceded by an assistant `tool_use`/`tool_call` block carrying the same
    /// id. Persisting only the assistant *text* (and then the tool results)
    /// leaves the results orphaned, so the next replay is rejected with HTTP
    /// 400.
    ///
    /// Shapes emitted (see the inline comments for the API-compat rationale):
    /// - no reasoning, ≤1 call, and the provider doesn't require the
    ///   `reasoning_content` field: optional text message + one `ToolCall`
    ///   message (unchanged simple path),
    /// - reasoning present, ≥2 parallel calls, or `requires_reasoning_content`
    ///   is set: exactly ONE `ReasonedResponse` message carrying reasoning +
    ///   text + all calls.
    ///
    /// `requires_reasoning_content` is true for providers whose thinking
    /// mode (e.g. DeepSeek) rejects a replayed assistant message that omits
    /// `reasoning_content` entirely -- even on a turn that produced none --
    /// with a deterministic 400 on every later request built from that
    /// history. Forcing the `ReasonedResponse` shape (with `reasoning: ""`)
    /// for such providers keeps the field present regardless of whether this
    /// particular turn reasoned. See
    /// [`ServerState::requires_reasoning_content_field`].
    fn create_assistant_tool_call_messages(
        text: &str,
        tool_calls: &[ToolCall],
        reasoning_content: Option<&str>,
        requires_reasoning_content: bool,
        replay: Option<&drift_core::ProviderReplay>,
    ) -> Vec<Message> {
        // Builds a ToolCallInfo, defaulting non-object arguments to `{}`:
        // MCP tools can produce null inputs (e.g. contexts__status with no
        // arguments) and Anthropic requires tool_use.input to be an object.
        let to_info = |tc: &ToolCall| {
            let mut info = ToolCallInfo::new(tc.name.clone());
            if let Some(id) = &tc.id {
                info.id(id.clone());
            }
            let input =
                if tc.arguments.is_object() { tc.arguments.clone() } else { serde_json::json!({}) };
            info.input(input);
            info
        };

        let has_reasoning = reasoning_content.is_some_and(|r| !r.is_empty());
        // The simple, reasoning-less shapes below serialize with no
        // `reasoning_content` field at all. A thinking-mode provider treats
        // that as malformed regardless of whether this turn reasoned, so
        // such providers always take the `ReasonedResponse` branch instead.
        let replay = replay.filter(|r| !r.is_empty());
        let use_simple_shape = !has_reasoning && !requires_reasoning_content && replay.is_none();

        // A single plain tool call stays the simple `ToolCall` variant; text
        // (when present) precedes it as its own message. Anthropic-side
        // conversion merges consecutive same-role messages into blocks, and
        // OpenAI-side accepts assistant text directly before a tool-call
        // assistant message.
        if use_simple_shape && tool_calls.len() == 1 && text.is_empty() {
            return vec![Message::Assistant(aisdk::core::AssistantMessage {
                content: LanguageModelResponseContentType::ToolCall(to_info(&tool_calls[0])),
                usage: None,
            })];
        }

        if use_simple_shape && tool_calls.len() <= 1 {
            // Text plus at most one call: text message, then the call.
            let mut messages = Vec::with_capacity(2);
            if !text.is_empty() {
                messages.push(Message::Assistant(aisdk::core::AssistantMessage {
                    content: LanguageModelResponseContentType::Text(text.to_string()),
                    usage: None,
                }));
            }
            if let Some(tc) = tool_calls.first() {
                messages.push(Message::Assistant(aisdk::core::AssistantMessage {
                    content: LanguageModelResponseContentType::ToolCall(to_info(tc)),
                    usage: None,
                }));
            }
            return messages;
        }

        // Reasoning present, or multiple (parallel) tool calls: emit ONE
        // message carrying reasoning + text + all calls.
        //
        // Parallel calls must never be persisted as consecutive single-call
        // assistant messages: Anthropic-shaped APIs tolerate that shape, but
        // OpenAI-shaped ones (OpenAI, DeepSeek) reject its replay with HTTP
        // 400 ("An assistant message with 'tool_calls' must be followed by
        // tool messages responding to each 'tool_call_id'"), which broke
        // switching a session from an Anthropic-shaped provider to an
        // OpenAI-shaped one. One `ReasonedResponse` message serializes to the
        // canonical form both API families accept: a single assistant turn
        // with every call attached (empty reasoning/text are skipped by the
        // provider conversions).
        //
        // Thinking models (e.g. DeepSeek) additionally require the
        // assistant's `reasoning_content` to be replayed alongside its tool
        // calls — without it the continuation fails with HTTP 400
        // ("reasoning_content in the thinking mode must be passed back").
        //
        // A provider's own reasoning state for this turn (`replay`) rides along in the message's
        // extensions, so the next call of the same turn can send it back instead of paying for
        // the model to reason again.
        let extensions = aisdk::extensions::Extensions::default();
        if let Some(replay) = replay {
            extensions.insert(replay.clone());
        }
        vec![Message::Assistant(aisdk::core::AssistantMessage {
            content: LanguageModelResponseContentType::ReasonedResponse {
                reasoning: reasoning_content.unwrap_or_default().to_string(),
                text: text.to_string(),
                tool_calls: tool_calls.iter().map(to_info).collect(),
                extensions,
            },
            usage: None,
        })]
    }

    /// Creates an aisdk Tool message from our ToolResult.
    ///
    /// A successful result whose JSON output carries a top-level `media`
    /// array (the convention `media_read` and any future vision-capable
    /// tool use — see `drift_tools::tools::media::MediaReadTool`) is split:
    /// `media` is lifted into `ToolResultInfo::media` so provider
    /// conversions embed it as a native image content block, and the field
    /// is removed from the JSON `output` sent alongside it -- otherwise the
    /// same base64 payload would be duplicated in both the text and image
    /// parts of the `tool_result`, wasting tokens on a copy the model never
    /// reads as text.
    fn create_tool_message(result: &ToolResult) -> Message {
        let mut tool_info = AisdkToolResultInfo::new(&result.name);
        if let Some(id) = &result.id {
            tool_info.id(id.clone());
        }
        if result.is_error {
            tool_info.output(serde_json::json!({ "error": result.content }));
            return Message::Tool(tool_info);
        }

        let mut content = result.content.clone();
        if let Some(media) = Self::extract_tool_media(&mut content) {
            tool_info.media(media);
        }
        tool_info.output(content);
        Message::Tool(tool_info)
    }

    /// Removes and converts a top-level `media: [{data, mime_type}, ...]`
    /// array from `content` in place, returning the converted attachments
    /// (or `None` when absent/malformed — a tool result without this exact
    /// shape is left completely untouched, `content` included).
    ///
    /// This is the last line of defense before an entry becomes a native
    /// image content block sent to the provider: any tool -- not just
    /// `media_read` -- could in principle report `media` for bytes that
    /// aren't actually a decodable image (a bug, a misbehaving MCP tool, a
    /// script). `drift_tools::validate_and_cap_tool_media` decodes and caps
    /// each entry the same way `media_read` itself does; an entry that
    /// fails to decode as an image is dropped rather than forwarded, since
    /// sending it anyway would fail opaquely at request time ("Could not
    /// process image") instead of being caught here, and would keep
    /// failing on every subsequent turn for as long as it stays in the
    /// session's in-memory history.
    fn extract_tool_media(
        content: &mut serde_json::Value,
    ) -> Option<Vec<aisdk::core::messages::MediaContent>> {
        let obj = content.as_object_mut()?;
        let raw = obj.remove("media")?;
        let media: Vec<aisdk::core::messages::MediaContent> = raw
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let data = entry.get("data")?.as_str()?;
                let mime_type = entry.get("mime_type")?.as_str()?;
                let (data, mime_type) = drift_tools::validate_and_cap_tool_media(
                    data,
                    mime_type,
                    drift_tools::DEFAULT_MAX_BYTES,
                    drift_tools::DEFAULT_MAX_DIMENSION_PX,
                )?;
                Some(aisdk::core::messages::MediaContent::new(data, mime_type))
            })
            .collect();
        if media.is_empty() {
            // Nothing usable was extracted (not an array, or every entry was
            // malformed/undecodable): put `media` back rather than silently
            // dropping the field the caller might still want to see as
            // plain JSON text.
            obj.insert("media".to_string(), raw);
            return None;
        }
        Some(media)
    }

    /// Builds and sends a per-turn `SessionUpdate::UsageUpdate` notification.
    ///
    /// Reads the post-accumulation session totals and emits a `UsageUpdate`
    /// with a `_meta` breakdown (turn-level and session-level counters).
    /// Best-effort: any channel error is silently discarded.
    async fn send_usage_update(
        state: &ServerState,
        session_id: &DriftSessionId,
        usage: &drift_provider::TokenUsage,
        model_used: Option<&str>,
        sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) {
        let sink = match sink {
            Some(s) => s,
            None => return,
        };

        let totals = match state.session_manager.session_brief(session_id).await {
            Ok(s) => s.token_usage,
            Err(_) => return,
        };

        let mut meta = serde_json::Map::new();
        meta.insert("input".into(), usage.input_tokens.into());
        meta.insert("output".into(), usage.output_tokens.into());
        meta.insert("cacheRead".into(), usage.cache_read_tokens.into());
        meta.insert("cacheNew".into(), usage.cache_creation_tokens.into());
        meta.insert("turnTotal".into(), usage.total().into());
        meta.insert("sessionCacheHitTokens".into(), totals.cache_hit_tokens.into());
        meta.insert("sessionTotalTokens".into(), totals.total_tokens.into());

        // Human-readable (M/K) variants for clients that surface `_meta`.
        // `usedHuman` mirrors the numeric `used` field on the notification
        // itself (context_total(): input + cache_read + cache_creation +
        // output — how much of the context window this turn occupies), not
        // `total()` (the billable/cost total, which excludes fresh input).
        // The two must agree since both describe the "used" side of the
        // used/size context-budget pair shown to the client.
        meta.insert("usedHuman".into(), format_token_count(usage.context_total()).into());
        meta.insert("sizeHuman".into(), format_token_count(state.context_window).into());
        meta.insert("inputHuman".into(), format_token_count(usage.input_tokens).into());
        meta.insert("outputHuman".into(), format_token_count(usage.output_tokens).into());
        meta.insert("turnTotalHuman".into(), format_token_count(usage.total()).into());
        if let Some(m) = model_used {
            meta.insert("model".into(), m.into());
        }
        meta.insert(
            "sessionTotalTokensHuman".into(),
            format_token_count(totals.total_tokens).into(),
        );

        let update = SessionUpdate::UsageUpdate(
            UsageUpdate::new(usage.context_total(), state.context_window).meta(meta),
        );
        let notification = SessionNotification::new(SessionId::new(session_id.0.clone()), update);
        let _ = sink.send(notification);
    }

    /// Runs one provider turn with reactive context-compaction recovery.
    ///
    /// On a "context too long" rejection (and when compaction is enabled),
    /// summarizes older messages via the provider, persists a single detectable
    /// summary in place of them, and retries — bounded by `max_rounds`,
    /// shrinking the kept window each round. Surfaces the original error if
    /// recovery is impossible or summarization itself fails.
    /// Builds the LLM tool list: built-in registry tools plus any tools
    /// exposed by currently-connected MCP servers (config- and
    /// session-connected alike, resolved live so newly-connected servers are
    /// visible), plus the schema-only special tools. When `filter` is `Some`,
    /// only tools whose names appear in it are included — this applies to
    /// registry tools, MCP tools (namespaced `server__tool`), and the special
    /// tools alike, so a filter matching nothing yields an empty list. MCP
    /// listing failures are logged and skipped rather than aborting the turn.
    /// Decides which client-side tools to surface to the model: canonical
    /// spec tools whose gating capability the client advertised, plus every
    /// declared `_`-prefixed extension tool -- minus any name shadowed by a
    /// built-in registry entry (built-ins always win a collision, matching
    /// the routing rule in `execute_tool_calls_inner`) and any name excluded
    /// by `filter`. Pure function of its inputs so gating is unit-testable
    /// without a live connection.
    fn plan_client_tools(
        caps: Option<&ClientCapabilities>,
        ext_tools: &[drift_tools::ClientExtTool],
        registry: &ToolRegistry,
        filter: Option<&[String]>,
    ) -> Vec<PlannedClientTool> {
        let mut planned = Vec::new();
        if let Some(caps) = caps {
            for tool in drift_tools::CANONICAL_CLIENT_TOOLS {
                let enabled = match tool.gate {
                    drift_tools::ClientCapabilityGate::FsReadTextFile => caps.fs.read_text_file,
                    drift_tools::ClientCapabilityGate::FsWriteTextFile => caps.fs.write_text_file,
                    drift_tools::ClientCapabilityGate::Terminal => caps.terminal,
                };
                if !enabled
                    || registry.get(tool.tool_name).is_some()
                    || filter.is_some_and(|names| !names.iter().any(|n| n == tool.tool_name))
                {
                    continue;
                }
                let schema: schemars::Schema = serde_json::from_value(
                    drift_tools::canonical_client_tool_schema(tool.tool_name)
                        .expect("every canonical client tool has a schema"),
                )
                .expect("canonical client tool schemas are valid");
                planned.push(PlannedClientTool {
                    tool_name: tool.tool_name.to_string(),
                    description: tool.description.to_string(),
                    schema,
                    wire_method: tool.wire_method.to_string(),
                });
            }
        }
        for ext in ext_tools {
            if registry.get(&ext.name).is_some()
                || filter.is_some_and(|names| !names.iter().any(|n| n == &ext.name))
            {
                continue;
            }
            let schema: schemars::Schema = serde_json::from_value(ext.input_schema.clone())
                .unwrap_or_else(|_| {
                    serde_json::from_value(serde_json::json!({"type": "object"})).unwrap()
                });
            planned.push(PlannedClientTool {
                tool_name: ext.name.clone(),
                description: format!("[client-side tool] {}", ext.description),
                schema,
                wire_method: ext.name.clone(),
            });
        }
        planned
    }

    /// Builds a [`drift_tools::ClientToolInvoker`] over one of the
    /// session's live ACP connections, or `None` when the session has no
    /// registered connection (chat mode, tests, or before its first
    /// `session/prompt`). Client-side tools are only surfaced/executable
    /// when this is `Some`. Uses [`ConnectionRegistry::pick_one`]: a
    /// client-tool invocation is a single request/response round-trip that
    /// must resolve against exactly one client, so when more than one is
    /// attached to the session the oldest still-open connection is picked
    /// deterministically rather than asking all of them.
    async fn client_tool_invoker(
        state: &ServerState,
        session_id: &str,
    ) -> Option<Arc<dyn drift_tools::ClientToolInvoker>> {
        let connection = state.connections.pick_one(session_id).await?;
        Some(Arc::new(crate::client_tool_invoker::AcpClientToolInvoker::new(
            session_id.to_string(),
            connection,
        )))
    }

    async fn build_llm_tool_list(
        state: &ServerState,
        filter: Option<&[String]>,
        session_context: SessionContext,
    ) -> aisdk::core::tools::ToolList {
        let session_id_for_client_tools = session_context.session_id.0.clone();
        // This session's *actually effective* mode (its `session/set_mode`
        // override if one was installed, else the server-wide default) --
        // not `state.permissions.mode`, which is only ever the latter and
        // would leave a session bypassed via `session/set_mode` still
        // enforced against the registry's static, process-startup-time
        // policy here. See `create_filtered_tool_list_from_registry`'s doc.
        let bypass = state
            .permissions
            .effective_mode(&session_id_for_client_tools)
            .await
            .skips_permission_checks();
        let mut tool_list = create_cancellable_tool_list_from_registry(
            &state.tool_registry,
            filter,
            session_context,
            bypass,
            true,
        );
        match state.mcp_client_manager.list_tools_with_schema().await {
            Ok(mcp_tools) => {
                for info in mcp_tools {
                    if filter.is_some_and(|names| !names.contains(&info.name)) {
                        continue;
                    }
                    tool_list.add_tool(drift_provider::create_mcp_aisdk_tool(
                        info,
                        Arc::clone(&state.mcp_client_manager),
                    ));
                }
            }
            Err(e) => {
                tracing::warn!("Failed to list MCP tools for LLM tool list: {}", e);
            }
        }
        // Client-side tools: canonical spec methods gated on the client's
        // advertised capabilities, plus any `_`-prefixed extension tools the
        // client declared in initialize's `_meta.clientTools`. Both execute
        // on the connected ACP client -- never on the agent host -- via a
        // real ClientToolInvoker over the session's live connection, exactly
        // mirroring how MCP tools carry a live async execute. No connection
        // for this session (chat mode, tests, or pre-first-prompt) means no
        // client tools: they'd have nowhere to run.
        let client_invoker = Self::client_tool_invoker(state, &session_id_for_client_tools).await;
        if let Some(invoker) = client_invoker {
            let caps = state.client_capabilities.read().await.clone();
            let ext_tools = state.client_ext_tools.read().await.clone();
            for spec in
                Self::plan_client_tools(caps.as_ref(), &ext_tools, &state.tool_registry, filter)
            {
                tool_list.add_tool(drift_provider::create_client_aisdk_tool(
                    spec.tool_name,
                    spec.description,
                    spec.schema,
                    spec.wire_method,
                    Arc::clone(&invoker),
                ));
            }
        }
        // Schema-only special tools: surfaced to the LLM but intercepted in the
        // loop. Their placeholder execute is never used — pre-executed results
        // are filtered out and re-run out-of-band where async + SessionManager
        // + prompter are in scope.
        if filter.is_none_or(|names| names.iter().any(|n| n == drift_tools::ASK_USER_TOOL_NAME)) {
            let ask_user_schema: schemars::Schema =
                serde_json::from_value(drift_tools::ask_user_tool_schema())
                    .expect("ask_user schema is valid");
            tool_list.add_tool(drift_provider::create_aisdk_tool(
                drift_tools::ASK_USER_TOOL_NAME.to_string(),
                drift_tools::ask_user_tool_description().to_string(),
                ask_user_schema,
                |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
            ));
        }
        if state.config.code_mode_enabled()
            && filter
                .is_none_or(|names| names.iter().any(|n| n == drift_tools::CODE_EXEC_TOOL_NAME))
        {
            let code_exec_schema: schemars::Schema =
                serde_json::from_value(drift_tools::code_exec_tool_schema())
                    .expect("code_exec schema is valid");
            tool_list.add_tool(drift_provider::create_aisdk_tool(
                drift_tools::CODE_EXEC_TOOL_NAME.to_string(),
                drift_tools::code_exec_tool_description(),
                code_exec_schema,
                |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
            ));
        }
        if filter.is_none_or(|names| names.iter().any(|n| n == drift_tools::PLAN_TOOL_NAME)) {
            let plan_schema: schemars::Schema =
                serde_json::from_value(drift_tools::plan_tool_schema())
                    .expect("plan schema is valid");
            tool_list.add_tool(drift_provider::create_aisdk_tool(
                drift_tools::PLAN_TOOL_NAME.to_string(),
                drift_tools::plan_tool_description().to_string(),
                plan_schema,
                |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
            ));
        }
        if filter.is_none_or(|names| names.iter().any(|n| n == drift_tools::COMPACT_TOOL_NAME)) {
            let compact_schema: schemars::Schema =
                serde_json::from_value(drift_tools::compact_tool_schema())
                    .expect("compact schema is valid");
            tool_list.add_tool(drift_provider::create_aisdk_tool(
                drift_tools::COMPACT_TOOL_NAME.to_string(),
                drift_tools::compact_tool_description().to_string(),
                compact_schema,
                |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
            ));
        }
        if filter
            .is_none_or(|names| names.iter().any(|n| n == drift_tools::SCHEDULE_WAKEUP_TOOL_NAME))
        {
            let schedule_wakeup_schema: schemars::Schema =
                serde_json::from_value(drift_tools::schedule_wakeup_tool_schema())
                    .expect("schedule_wakeup schema is valid");
            tool_list.add_tool(drift_provider::create_aisdk_tool(
                drift_tools::SCHEDULE_WAKEUP_TOOL_NAME.to_string(),
                drift_tools::schedule_wakeup_tool_description().to_string(),
                schedule_wakeup_schema,
                |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
            ));
        }
        if filter.is_none_or(|names| {
            names.iter().any(|n| n == drift_tools::SESSION_INFO_UPDATE_TOOL_NAME)
        }) {
            let session_info_update_schema: schemars::Schema =
                serde_json::from_value(drift_tools::session_info_update_tool_schema())
                    .expect("session_info_update schema is valid");
            tool_list.add_tool(drift_provider::create_aisdk_tool(
                drift_tools::SESSION_INFO_UPDATE_TOOL_NAME.to_string(),
                drift_tools::session_info_update_tool_description().to_string(),
                session_info_update_schema,
                |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
            ));
        }
        if filter.is_none_or(|names| names.iter().any(|n| n == drift_tools::DELEGATE_TOOL_NAME)) {
            let delegate_schema: schemars::Schema =
                serde_json::from_value(drift_tools::delegate_tool_schema())
                    .expect("delegate schema is valid");
            tool_list.add_tool(drift_provider::create_aisdk_tool(
                drift_tools::DELEGATE_TOOL_NAME.to_string(),
                drift_tools::delegate_tool_description().to_string(),
                delegate_schema,
                |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
            ));
        }
        if filter
            .is_none_or(|names| names.iter().any(|n| n == drift_tools::DELEGATION_CHECK_TOOL_NAME))
        {
            let delegation_check_schema: schemars::Schema =
                serde_json::from_value(drift_tools::delegation_check_tool_schema())
                    .expect("delegation_check schema is valid");
            tool_list.add_tool(drift_provider::create_aisdk_tool(
                drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
                drift_tools::delegation_check_tool_description().to_string(),
                delegation_check_schema,
                |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
            ));
        }
        if filter.is_none_or(|names| names.iter().any(|n| n == drift_tools::AGENT_PEERS_TOOL_NAME))
        {
            let agent_peers_schema: schemars::Schema =
                serde_json::from_value(drift_tools::agent_peers_tool_schema())
                    .expect("agent_peers schema is valid");
            tool_list.add_tool(drift_provider::create_aisdk_tool(
                drift_tools::AGENT_PEERS_TOOL_NAME.to_string(),
                drift_tools::agent_peers_tool_description().to_string(),
                agent_peers_schema,
                |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
            ));
        }
        for (name, description, schema) in [
            (
                drift_tools::SESSION_LIST_TOOL_NAME,
                drift_tools::session_list_tool_description(),
                drift_tools::session_list_tool_schema(),
            ),
            (
                drift_tools::PROMPT_TOOL_NAME,
                drift_tools::prompt_tool_description(),
                drift_tools::prompt_tool_schema(),
            ),
            (
                drift_tools::AGENT_OPEN_TOOL_NAME,
                drift_tools::agent_open_tool_description(),
                drift_tools::agent_open_tool_schema(),
            ),
            (
                drift_tools::AGENT_SESSION_TOOL_NAME,
                drift_tools::agent_session_tool_description(),
                drift_tools::agent_session_tool_schema(),
            ),
            (
                drift_tools::AGENT_PROMPT_TOOL_NAME,
                drift_tools::agent_prompt_tool_description(),
                drift_tools::agent_prompt_tool_schema(),
            ),
            (
                drift_tools::AGENT_CLOSE_TOOL_NAME,
                drift_tools::agent_close_tool_description(),
                drift_tools::agent_close_tool_schema(),
            ),
        ] {
            if filter.is_none_or(|names| names.iter().any(|n| n == name)) {
                let schema: schemars::Schema =
                    serde_json::from_value(schema).expect("agent tool schema is valid");
                tool_list.add_tool(drift_provider::create_aisdk_tool(
                    name.to_string(),
                    description.to_string(),
                    schema,
                    |_input| Ok(serde_json::json!({ "note": "intercepted" }).to_string()),
                ));
            }
        }
        // A tool the policy forbids is not even offered, so the model does not waste turns on
        // it. This is courtesy, not the control: see `policy_refusal` for the check that holds.
        if let Some(policy) = state.config.worker_policy.as_ref()
            && !policy.disabled_tools.is_empty()
        {
            let mut tools = tool_list.tools.lock().unwrap_or_else(|p| p.into_inner());
            tools.retain(|t| !policy.is_tool_disabled(&t.name));
        }
        tool_list
    }

    async fn generate_with_compaction_progress(
        state: &ServerState,
        session_id: &DriftSessionId,
        progress: tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) -> AcpServerResult<drift_provider::GenerateResponse> {
        let streaming = ServerState { stream: true, ..state.clone() };
        Self::generate_with_compaction(&streaming, session_id, &Some(progress), usage_sink).await
    }

    pub(crate) async fn generate_with_compaction(
        state: &ServerState,
        session_id: &DriftSessionId,
        stream_sink: &Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) -> AcpServerResult<drift_provider::GenerateResponse> {
        Self::maybe_proactively_compact(state, session_id, usage_sink).await;

        let ctx = Self::make_session_context(state, session_id).await;
        let tool_list = Self::build_llm_tool_list(state, None, ctx).await;
        let mut messages = state.session_manager.messages_for_generation(session_id).await?;

        let mut last_err = match Self::call_provider_logged(
            state,
            session_id,
            messages.clone(),
            tool_list.clone(),
            stream_sink,
        )
        .await
        {
            Ok(resp) => return Ok(resp),
            Err(e) => e,
        };

        if !state.compaction.enabled || !drift_provider::is_context_overflow(&last_err) {
            return Err(last_err.into());
        }

        let mut round: u32 = 0;
        while round < state.compaction.max_rounds {
            round += 1;
            let keep = std::cmp::max(2, state.compaction.keep_recent_messages >> (round - 1));
            match Self::compact_once(state, session_id, keep, usage_sink).await {
                Ok(0) => break,  // nothing left to compact
                Ok(_) => {}      // summarized; retry below
                Err(_) => break, // summarization failed -> surface original error
            }
            messages = state.session_manager.get_messages(session_id).await?;

            match Self::call_provider_logged(
                state,
                session_id,
                messages.clone(),
                tool_list.clone(),
                stream_sink,
            )
            .await
            {
                Ok(resp) => return Ok(resp),
                Err(e) if drift_provider::is_context_overflow(&e) => {
                    last_err = e;
                    continue;
                }
                Err(e) => return Err(e.into()),
            }
        }

        Err(last_err.into())
    }

    /// Proactive (pre-emptive) compaction check, run before a turn's first
    /// provider call. Compares the prior turn's reported context occupancy
    /// (`Session::last_context_tokens`, one-turn-stale but free — no new
    /// tokenizer estimate of the pending request) against `context_window`:
    ///
    /// - At or above `auto_compact_threshold`: compacts now (best-effort; a
    ///   failure here is logged and swallowed, since the existing *reactive*
    ///   post-error path remains the safety net if the turn then overflows).
    /// - At or above `auto_compact_warn_threshold` but below the compact
    ///   threshold: emits an advisory notice only, no history mutation.
    /// - Below both, or `auto_compact` disabled, or `context_window` unknown
    ///   (`0`): no-op.
    async fn maybe_proactively_compact(
        state: &ServerState,
        session_id: &DriftSessionId,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) {
        let window = state.compaction.effective_context_window(state.context_window);
        if !state.compaction.auto_compact || window == 0 {
            return;
        }
        let last_context_tokens = match state.session_manager.session_brief(session_id).await {
            Ok(s) => s.last_context_tokens,
            Err(_) => return,
        };
        let ratio = last_context_tokens as f32 / window as f32;

        if ratio >= state.compaction.auto_compact_threshold {
            let keep = std::cmp::max(2, state.compaction.keep_recent_messages);
            if let Err(e) = Self::compact_once(state, session_id, keep, usage_sink).await {
                tracing::warn!(
                    "Proactive compaction failed for session {} (ratio {:.2}): {}",
                    session_id.0,
                    ratio,
                    e
                );
            }
        } else if ratio >= state.compaction.auto_compact_warn_threshold {
            Self::emit_context_warning_notice(session_id, ratio, usage_sink).await;
        }
    }

    /// Emits an advisory (non-mutating) `session/update` notice that context
    /// occupancy has entered the warn band, ahead of proactive compaction
    /// actually running. Best-effort: a closed channel is ignored.
    async fn emit_context_warning_notice(
        session_id: &DriftSessionId,
        ratio: f32,
        sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) {
        let sink = match sink {
            Some(s) => s,
            None => return,
        };
        let update = SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            create_text_content_block(format!(
                "[context usage at {:.0}% — approaching auto-compact threshold]",
                ratio * 100.0
            )),
        ));
        let notification = SessionNotification::new(SessionId::new(session_id.0.clone()), update);
        let _ = sink.send(notification);
    }

    /// Summarizes older messages once, keeping the most recent `keep` verbatim.
    /// Replaces the summarized originals with a single detectable summary,
    /// persists the new history, and emits the client compaction notice.
    /// Returns the number of messages summarized (0 when there was nothing to
    /// compact). Used by both reactive overflow recovery and the LLM-invoked
    /// `compact` tool. Surfaces an error only when summarization or persistence
    /// fails.
    ///
    /// Callers must already hold `session_id`'s turn guard (see
    /// [`SessionManager::turn_guard`]) for their entire call -- every
    /// production call site (the `compact` tool, proactive compaction, and
    /// reactive overflow recovery) runs from inside `run_tool_calling_loop`
    /// or `execute_agent_turn`, both of which hold it for the whole turn in
    /// `handle_prompt_request`/`run_workflow`. `compact_once` does *not*
    /// acquire it itself: `tokio::sync::Mutex` is not reentrant, and every
    /// caller above is already nested inside the same turn's guard, so a
    /// second acquire here would deadlock. This still serializes compactions
    /// against each other (no two turns run concurrently for one session,
    /// so at most one is ever inside `compact_once` at a time) -- the
    /// remaining gap is `web_crawl`'s background completion message, which
    /// runs outside any turn and is instead handled by
    /// [`apply_compaction`](drift_core::SessionManager::apply_compaction)'s
    /// reconciliation below rather than by locking.
    pub(crate) async fn compact_once(
        state: &ServerState,
        session_id: &DriftSessionId,
        keep: usize,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) -> AcpServerResult<usize> {
        let messages = state.session_manager.get_messages(session_id).await?;
        let snapshot_len = messages.len();
        let raw_flags = state.session_manager.get_compactable_flags(session_id).await?;
        // Normalize flags to lockstep length (legacy sessions may lack them).
        let flags: Vec<bool> =
            (0..messages.len()).map(|i| raw_flags.get(i).copied().unwrap_or(true)).collect();
        let plan = drift_core::compaction::plan_compaction(&messages, keep, &flags);
        if plan.summarize.is_empty() {
            return Ok(0);
        }

        let summarized_count = plan.summarize.len();

        // `PreCompact` hooks: informational (no veto in v1, mirroring
        // SessionStart -- compaction is drift's own resource management, not
        // an action a hook can meaningfully block without risking a stuck
        // context-overflow recovery loop). Fired before the summarization
        // call so a hook can e.g. snapshot the full pre-compaction history.
        {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let input = lifecycle_hook_input(
                session_id,
                &cwd,
                HookEvent::PreCompact,
                serde_json::json!({
                    "message_count": messages.len(),
                    "summarize_count": summarized_count,
                    "keep_recent": keep,
                }),
            );
            let outcome = drift_tools::hooks_engine::run_hooks_with_path(
                &state.hooks,
                HookEvent::PreCompact,
                "",
                &input,
                state.resolved_path.as_deref(),
            )
            .await;
            if !matches!(outcome.decision, HookDecision::None) {
                tracing::debug!(
                    "PreCompact hook returned {:?} for session {}; PreCompact decisions \
                     are informational only in v1",
                    outcome.decision,
                    session_id.0
                );
            }
        }

        let summary_prompt =
            Self::build_summary_prompt(&plan.summarize, state.compaction.summary_style);
        let summary_text = {
            let provider = Self::effective_provider(state, session_id).await;
            let mut provider = drift_provider::acquire_generator(&provider).await;
            provider
                .generate_text(summary_prompt)
                .await
                .map_err(|e| AcpServerError::InvalidRequest(format!("summarization failed: {e}")))?
                .text
        };

        // Reconstruct history = head ++ [summary] ++ keep_from_middle ++ tail,
        // computing matching compactable flags: head/tail keep their original
        // flags, the summary is compactable, and the protected middle messages
        // stay uncompactable.
        let head_len = plan.head.len();
        let tail_len = plan.tail.len();
        let keep_mid_len = plan.keep_from_middle.len();
        let summary_msgs = Self::make_summary_messages(&summary_text);
        let summary_len = summary_msgs.len();

        let mut new_messages = plan.head;
        new_messages.extend(summary_msgs);
        new_messages.extend(plan.keep_from_middle);
        new_messages.extend(plan.tail);

        let mut new_flags = Vec::with_capacity(new_messages.len());
        new_flags.extend_from_slice(&flags[..head_len]);
        new_flags.extend(std::iter::repeat_n(true, summary_len));
        new_flags.extend(std::iter::repeat_n(false, keep_mid_len));
        new_flags.extend_from_slice(&flags[flags.len() - tail_len..]);

        // Reconciles against the session's *current* history instead of
        // blindly overwriting it with a plan computed from `messages` (a
        // snapshot taken before the slow `generate_text` call above): any
        // message appended concurrently since that snapshot -- e.g. a
        // `web_crawl` background task's completion message, which is not
        // itself covered by the turn lock held above since it runs outside
        // any turn -- is preserved rather than silently discarded. Returns
        // `false` (rare, since the turn lock above already serializes
        // same-session compactions) if a concurrent compaction already
        // shrank history below what this plan was computed against; in that
        // case this compaction's work is redundant and its result is
        // dropped rather than re-summarizing on top of an already-summarized
        // history.
        let applied = state
            .session_manager
            .apply_compaction(session_id, snapshot_len, new_messages, new_flags)
            .await?;
        if !applied {
            return Ok(0);
        }
        if let Err(e) = state
            .session_manager
            .record_event(
                session_id,
                TrajectoryEvent::Compaction {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    summarized_count,
                },
            )
            .await
        {
            tracing::warn!("Failed to record compaction event for session {}: {}", session_id.0, e);
        }
        Self::emit_compaction_notice(session_id, summarized_count, usage_sink).await;

        // `PostCompact` hooks: fired after the compacted history has been
        // applied and persisted, so a hook observes the final state (e.g.
        // for metrics or an external audit log). Best-effort like every
        // post-hoc event: there is nothing left to block.
        {
            let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
            let new_count =
                state.session_manager.message_count(session_id).await.unwrap_or_default();
            let input = lifecycle_hook_input(
                session_id,
                &cwd,
                HookEvent::PostCompact,
                serde_json::json!({
                    "summarized_count": summarized_count,
                    "message_count": new_count,
                }),
            );
            drift_tools::hooks_engine::run_hooks_with_path(
                &state.hooks,
                HookEvent::PostCompact,
                "",
                &input,
                state.resolved_path.as_deref(),
            )
            .await;
        }
        Ok(summarized_count)
    }

    /// Wraps [`Self::call_provider`] with per-session I/O logging: records the
    /// request before the call, each streaming chunk as it arrives, and the
    /// response (or error) after, each to the session's `io.jsonl`. Logging
    /// failures are warnings, never fatal.
    async fn call_provider_logged(
        state: &ServerState,
        session_id: &DriftSessionId,
        messages: aisdk::core::messages::Messages,
        tool_list: aisdk::core::tools::ToolList,
        stream_sink: &Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
    ) -> drift_provider::DriftProviderResult<drift_provider::GenerateResponse> {
        let rendered: Vec<serde_json::Value> = messages
            .iter()
            .map(|m| {
                serde_json::to_value(StoredMessage::from(m)).unwrap_or(serde_json::Value::Null)
            })
            .collect();
        if let Err(e) = state.session_manager.record_io_request(session_id, rendered).await {
            tracing::warn!("Failed to record io request for session {}: {}", session_id.0, e);
        }

        // When streaming, interpose a forwarding task that logs every chunk to
        // `io.jsonl` so dropped/missing deltas can be identified by comparing
        // the stream-chunk records with the final assembled result.
        let (interposer, interposer_handle) = match stream_sink {
            Some(original_sink) => {
                let (interposer_tx, mut interposer_rx) =
                    tokio::sync::mpsc::unbounded_channel::<drift_provider::StreamDelta>();
                let mgr = state.session_manager.clone();
                let sid = session_id.clone();
                let forward_to = original_sink.clone();
                let handle = tokio::spawn(async move {
                    let mut seq: u64 = 0;
                    while let Some(delta) = interposer_rx.recv().await {
                        seq += 1;
                        if matches!(delta, drift_provider::StreamDelta::Activity) {
                            if forward_to.send(delta).is_err() {
                                break;
                            }
                            continue;
                        }
                        let (delta_type, content) = match &delta {
                            drift_provider::StreamDelta::Activity => continue,
                            drift_provider::StreamDelta::Text(t) => ("text_delta", t.clone()),
                            drift_provider::StreamDelta::Reasoning(r) => {
                                ("reasoning_delta", r.clone())
                            }
                        };
                        if let Err(e) =
                            mgr.record_io_stream_chunk(&sid, seq, delta_type, &content).await
                        {
                            tracing::warn!(
                                "Failed to record stream chunk for session {}: {}",
                                sid.0,
                                e
                            );
                        }
                        // Forward the delta to the original sink — a failure
                        // here means the client disconnected; we stop logging.
                        if forward_to.send(delta).is_err() {
                            break;
                        }
                    }
                });
                (Some(interposer_tx), Some(handle))
            }
            None => (None, None),
        };

        let diagnostic = crate::usage_diagnostics::GenerationDiagnostic::start(&session_id.0);
        let result = tracing::Instrument::instrument(
            Self::call_provider(state, session_id, messages, tool_list, &interposer),
            diagnostic.span(),
        )
        .await;
        diagnostic.finish(&result);

        // Drop the interposer sender so the forwarding task drains and exits.
        drop(interposer);
        if let Some(handle) = interposer_handle {
            let _ = handle.await;
        }

        // Log the final assembled result so stream chunks can be compared
        // against it to detect dropped deltas.
        if let Ok(resp) = &result {
            let event = ProviderIoEvent::StreamFinal {
                timestamp: chrono::Utc::now().to_rfc3339(),
                text: resp.text.clone(),
                reasoning_content: resp.reasoning_content.clone(),
            };
            if let Err(e) = state.session_manager.record_io_event(session_id, event).await {
                tracing::warn!("Failed to record stream final for session {}: {}", session_id.0, e);
            }
        }

        let event = match &result {
            Ok(resp) => ProviderIoEvent::Response {
                timestamp: chrono::Utc::now().to_rfc3339(),
                response: serde_json::to_value(resp).unwrap_or(serde_json::Value::Null),
            },
            Err(e) => ProviderIoEvent::Error {
                timestamp: chrono::Utc::now().to_rfc3339(),
                message: e.to_string(),
            },
        };
        if let Err(e) = state.session_manager.record_io_event(session_id, event).await {
            tracing::warn!("Failed to record io response for session {}: {}", session_id.0, e);
        }

        result
    }

    /// Issues a single provider call (streaming or not) over `messages`,
    /// resolved to `session_id`'s [`Self::effective_provider`] -- its own
    /// `_cc.leafai/provider/set` override if one is installed, else the server's
    /// startup default.
    async fn call_provider(
        state: &ServerState,
        session_id: &DriftSessionId,
        messages: aisdk::core::messages::Messages,
        tool_list: aisdk::core::tools::ToolList,
        stream_sink: &Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
    ) -> drift_provider::DriftProviderResult<drift_provider::GenerateResponse> {
        let provider = Self::effective_provider(state, session_id).await;
        let mut provider = drift_provider::acquire_generator(&provider).await;
        // Synced here, on the generator this call is about to use, rather
        // than via a separate standalone `provider.lock().await` earlier in
        // the turn (the previous behavior of `ensure_system_message` and the
        // session-creation paths): that earlier acquisition contended for
        // the *same* mutex an already-running turn held for its entire LLM
        // HTTP round-trip, which made every subsequent `session/prompt` --
        // including slash commands, e.g. `/delegate`, which never reach
        // this function at all -- visibly stall until the in-flight
        // generation completed.
        //
        // `acquire_generator` is what lets *different sessions* generate at
        // the same time: a provider that can be snapshotted (every real
        // one) hands this call a private copy and releases the shared
        // mutex at once, instead of keeping it locked for the whole
        // round-trip. Never `lock().await` the provider around a
        // generation: that puts every other session's turn in line behind
        // this one.
        //
        // No `set_tool_documentation` here: the tool list already carries
        // every tool's description and JSON schema, and the Markdown
        // rendering `generate_tool_documentation` produces is the same
        // information again (~20 KB per request on the Anthropic path).
        // `docs/anthropic.md` records that the OAuth gate never depended
        // on body size, so nothing needs the duplicate.
        let effort = state
            .session_manager
            .session_config_option(session_id, Self::THINKING_CONFIG_ID)
            .await
            .filter(|value| value != "default" && Self::THINKING_LEVELS.contains(&value.as_str()));
        drift_provider::with_reasoning_effort(effort, async {
            match stream_sink {
                Some(sink) => {
                    provider
                        .generate_text_with_tools_streaming(messages, Some(tool_list), sink.clone())
                        .await
                }
                None => provider.generate_text_with_tools(messages, Some(tool_list)).await,
            }
        })
        .await
    }

    /// Builds the prompt for the summarization call from the messages being
    /// dropped. `summary_style` selects between a free-form prose instruction
    /// and a fixed-outline structured instruction (see
    /// [`crate::config::SummaryStyle`]); both still produce a single prose
    /// string that is inserted verbatim via [`Self::make_summary_messages`].
    fn build_summary_prompt(
        to_summarize: &[Message],
        summary_style: crate::config::SummaryStyle,
    ) -> aisdk::core::messages::Messages {
        use aisdk::core::messages::{SystemMessage, UserMessage};
        let mut transcript = String::new();
        for m in to_summarize {
            transcript.push_str(&Self::render_message_for_summary(m));
            transcript.push('\n');
        }
        let instruction = match summary_style {
            crate::config::SummaryStyle::Prose => {
                "You are compacting a conversation to save context. \
                Summarize the following earlier messages into a concise summary that \
                preserves key facts, decisions, tool results, and open tasks. Write \
                in plain prose. Do not omit information needed to continue the task."
            }
            crate::config::SummaryStyle::Structured => {
                "You are compacting a conversation to save context. Summarize the \
                following earlier messages so the conversation can be continued without \
                losing any information needed to keep working. Write the summary as \
                these sections, in order:\n\n\
                1. Primary Request and Intent\n\
                2. Key Technical Concepts\n\
                3. Files and Code Sections (with relevant snippets)\n\
                4. Errors and Fixes\n\
                5. Problem Solving (approach and reasoning so far)\n\
                6. All user messages verbatim\n\
                7. Pending Tasks\n\
                8. Current Work and Next Step\n\n\
                Omit a section entirely if nothing in the conversation is relevant to it."
            }
        };
        vec![
            Message::System(SystemMessage::new(instruction)),
            Message::User(UserMessage::new(format!(
                "Earlier conversation to summarize:\n\n{transcript}"
            ))),
        ]
    }

    /// Renders one message as a single transcript line for summarization input.
    fn render_message_for_summary(m: &Message) -> String {
        use aisdk::core::language_model::LanguageModelResponseContentType as Content;
        match m {
            Message::System(s) => format!("[system] {}", s.content),
            Message::Developer(d) => format!("[developer] {d}"),
            Message::User(u) => format!("[user] {}", u.content),
            Message::Assistant(a) => {
                let body = match &a.content {
                    Content::Text(t) => t.clone(),
                    Content::Reasoning { content, .. } => format!("(reasoning) {content}"),
                    Content::ToolCall(tc) => format!("(tool call: {})", tc.tool.name),
                    Content::ReasonedResponse { text, tool_calls, .. } => {
                        let names: Vec<&str> =
                            tool_calls.iter().map(|c| c.tool.name.as_str()).collect();
                        if names.is_empty() {
                            text.clone()
                        } else {
                            format!("{text} (tool calls: {})", names.join(", "))
                        }
                    }
                    Content::NotSupported(s) => format!("(unsupported: {s})"),
                };
                format!("[assistant] {body}")
            }
            Message::Tool(t) => {
                let rendered = match &t.output {
                    Ok(v) => v.to_string(),
                    Err(e) => format!("error: {e}"),
                };
                format!("[tool result {}] {}", t.tool.name, rendered)
            }
        }
    }

    /// Builds the synthetic User+Assistant pair that carries the summary. The
    /// User message bears `COMPACTION_MARKER` so it is detectable and is folded
    /// (not duplicated) on subsequent compactions.
    fn make_summary_messages(summary: &str) -> Vec<Message> {
        use aisdk::core::messages::{AssistantMessage, UserMessage};
        use drift_core::compaction::COMPACTION_MARKER;
        vec![
            Message::User(UserMessage::new(format!("{COMPACTION_MARKER} {summary}"))),
            Message::Assistant(AssistantMessage::from("Understood.".to_string())),
        ]
    }

    /// Emits a client-visible `AgentThoughtChunk` notice that compaction ran.
    /// Best-effort: a closed channel is ignored.
    /// Emits the always-on HTTP 429 notice: which model was rate limited and
    /// the raw provider error. Sent whether or not a `{429}` nudge is
    /// configured; callers without a sink still get the tracing warning.
    async fn emit_rate_limit_notice(
        session_id: &DriftSessionId,
        model: &str,
        err: &AcpServerError,
        sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) {
        let sink = match sink {
            Some(s) => s,
            None => return,
        };
        let update = SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            create_text_content_block(format!("[rate limited: HTTP 429 from {model}: {err}]")),
        ));
        let notification = SessionNotification::new(SessionId::new(session_id.0.clone()), update);
        let _ = sink.send(notification);
    }

    async fn emit_compaction_notice(
        session_id: &DriftSessionId,
        summarized_count: usize,
        sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) {
        let sink = match sink {
            Some(s) => s,
            None => return,
        };
        let update =
            SessionUpdate::AgentThoughtChunk(ContentChunk::new(create_text_content_block(
                format!("[context compacted: summarized {summarized_count} earlier messages]"),
            )));
        let notification = SessionNotification::new(SessionId::new(session_id.0.clone()), update);
        let _ = sink.send(notification);
    }

    /// Gets the current state of the server.
    pub fn state(&self) -> &ServerState {
        &self.state
    }

    /// Stops every background task of every session. Called as the process ends: a command or
    /// script left running would outlive the agent that started it, unseen and unreportable.
    /// Returns how many were running.
    pub async fn stop_all_background_tasks(&self) -> usize {
        self.state.session_manager.cancel_every_background_task().await
    }

    /// Gets the list of registered tool names.
    pub fn list_tools(&self) -> Vec<String> {
        self.state.tool_registry.list()
    }

    /// Runs a workflow definition step-by-step, following transitions.
    pub async fn run_workflow(
        state: ServerState,
        session_id: &str,
        definition: &WorkflowDefinition,
        prompter: Option<Arc<dyn drift_tools::PermissionPrompter>>,
    ) -> AcpServerResult<String> {
        const MAX_TOTAL_ITERATIONS: u32 = 100;
        let sid = DriftSessionId(session_id.to_string());
        let mut engine = WorkflowEngine::new();

        engine
            .start_workflow(sid.clone(), definition.clone())
            .map_err(|e| AcpServerError::InvalidRequest(e.to_string()))?;

        let mut current_id = definition.steps.first().map(|s| s.id.clone()).unwrap_or_default();
        let mut total_iterations = 0;
        let mut final_text = String::new();

        while total_iterations < MAX_TOTAL_ITERATIONS {
            if current_id.is_empty() {
                break;
            }

            let step = match definition.steps.iter().find(|s| s.id == current_id) {
                Some(s) => s.clone(),
                None => {
                    return Err(AcpServerError::InvalidRequest(format!(
                        "Step not found: {}",
                        current_id
                    )));
                }
            };

            let timeout_secs = step
                .config
                .get("timeout_seconds")
                .and_then(|v| v.as_u64())
                .or(definition.globals.timeout_seconds)
                .unwrap_or(300);

            let workflow_ref = engine
                .get_workflow(&sid)
                .ok_or_else(|| AcpServerError::InvalidRequest("workflow not found".into()))?;

            let early_terminate = if step.step_type == StepType::Evaluate {
                step.config
                    .get("max_iterations")
                    .and_then(|v| v.as_u64())
                    .map(|v| v as u32)
                    .filter(|&max| workflow_ref.iteration_count >= max)
            } else {
                None
            };

            let context = StepContext {
                iteration_count: workflow_ref.iteration_count,
                total_iterations: total_iterations as u64,
            };

            let output = if let Some(max) = early_terminate {
                let early_output = StepOutput {
                    step_id: step.id.clone(),
                    success: true,
                    text: format!("max_iterations ({}) reached, terminating workflow", max),
                    data: serde_json::json!({"goal_met": true}),
                };
                engine
                    .execute_step_with_observers(&sid, &step, &context, || async move {
                        Ok::<_, AcpServerError>(early_output)
                    })
                    .await?
            } else {
                let state_clone = state.clone();
                let step_clone = step.clone();
                let globals_clone = definition.globals.clone();
                let sid_clone = sid.clone();
                let prompter_clone = prompter.clone();
                engine
                    .execute_step_with_observers(&sid, &step, &context, || async move {
                        match tokio::time::timeout(
                            Duration::from_secs(timeout_secs),
                            Self::execute_step(
                                &state_clone,
                                &sid_clone,
                                &step_clone,
                                &globals_clone,
                                prompter_clone,
                            ),
                        )
                        .await
                        {
                            Ok(result) => result,
                            Err(_elapsed) => Ok(StepOutput {
                                step_id: step_clone.id.clone(),
                                success: false,
                                text: format!("step timeout after {}s", timeout_secs),
                                data: serde_json::json!({"timeout": true}),
                            }),
                        }
                    })
                    .await?
            };

            final_text = output.text.clone();

            let mut updated_workflow = workflow_ref.clone();
            updated_workflow.step_outputs.insert(step.id.clone(), output.clone());
            if step.step_type == StepType::Evaluate {
                updated_workflow.iteration_count += 1;
            }
            engine.update_workflow(&sid, updated_workflow);

            let next = WorkflowEngine::evaluate_transitions(&step.transitions, &output);

            match next {
                Some(ref n) if n == "end" => break,
                Some(n) => current_id = n,
                None => break,
            }

            total_iterations += 1;
        }

        if total_iterations >= MAX_TOTAL_ITERATIONS {
            return Err(AcpServerError::InvalidRequest(format!(
                "Maximum total workflow iterations ({}) exceeded",
                MAX_TOTAL_ITERATIONS
            )));
        }

        Ok(final_text)
    }

    /// Dispatches a step to the appropriate executor based on its type.
    async fn execute_step(
        state: &ServerState,
        session_id: &DriftSessionId,
        step: &drift_core::workflow::Step,
        globals: &WorkflowGlobals,
        prompter: Option<Arc<dyn drift_tools::PermissionPrompter>>,
    ) -> AcpServerResult<StepOutput> {
        match step.step_type {
            StepType::Initialize => Self::execute_initialize(state, session_id, step).await,
            StepType::AgentTurn => {
                Self::execute_agent_turn(state, session_id, step, globals, prompter).await
            }
            StepType::ShellCommand => Self::execute_shell_command(step).await,
            StepType::HttpCall => Self::execute_http_call(step).await,
            StepType::McpCall => Self::execute_mcp_call(state, step).await,
            StepType::AcpSession => Self::execute_acp_session(state, session_id, step).await,
            StepType::Evaluate => Self::execute_evaluate(state, session_id, step).await,
            StepType::Script => Self::execute_script(state, step).await,
        }
    }

    /// Sets the system prompt with the workflow goal.
    async fn execute_initialize(
        state: &ServerState,
        session_id: &DriftSessionId,
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let goal = step
            .config
            .get("goal")
            .and_then(|v| v.as_str())
            .unwrap_or("Complete the assigned task.");
        let sys_prompt =
            step.config.get("system_prompt").and_then(|v| v.as_str()).map(|s| s.to_string());

        let system = sys_prompt.unwrap_or_else(|| {
            format!(
                "You are an AI assistant working to accomplish the following goal: {}\n\n\
                 Use tools when helpful. Provide your best response.",
                goal
            )
        });

        for msg in Message::builder().system(&system).user(goal).build() {
            state.session_manager.add_message(session_id, msg).await.ok();
        }

        Ok(StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: format!("initialized with goal: {}", goal),
            data: serde_json::json!({}),
        })
    }

    /// Executes an LLM interaction with tool calling support.
    async fn execute_agent_turn(
        state: &ServerState,
        session_id: &DriftSessionId,
        step: &drift_core::workflow::Step,
        globals: &WorkflowGlobals,
        prompter: Option<Arc<dyn drift_tools::PermissionPrompter>>,
    ) -> AcpServerResult<StepOutput> {
        let max_tool_iters = step
            .config
            .get("max_tool_iterations")
            .and_then(|v| v.as_u64())
            .map(|v| v as u32)
            .or(globals.max_tool_iterations)
            .unwrap_or(5);
        let step_tools: Option<Vec<String>> = step
            .config
            .get("tools")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .or_else(|| globals.tools.clone());

        let mut tool_iter = 0;
        let mut last_text = String::new();
        let spill = ToolResultSpill::for_session(state, session_id).await;
        let ctx = Self::make_session_context(state, session_id).await;

        while tool_iter < max_tool_iters {
            tool_iter += 1;
            let messages = state.session_manager.get_messages(session_id).await?;

            // Registry + MCP tools, narrowed by the step's `tools` filter when
            // present. A filter matching nothing yields an empty list, which
            // becomes `None` below so the provider gets no tools at all.
            let tool_list =
                Self::build_llm_tool_list(state, step_tools.as_deref(), ctx.clone()).await;

            let tools_option =
                if tool_list.tools.lock().unwrap().is_empty() { None } else { Some(tool_list) };

            let response = {
                let provider = Self::effective_provider(state, session_id).await;
                let mut provider = drift_provider::acquire_generator(&provider).await;
                provider.generate_text_with_tools(messages, tools_option).await?
            };

            last_text = response.text.clone();

            if response.tool_calls.is_empty() {
                state
                    .session_manager
                    .add_message(session_id, Message::Assistant(response.text.clone().into()))
                    .await?;
                break;
            }

            // Record tool use events
            for tc in &response.tool_calls {
                state
                    .session_manager
                    .record_event(
                        session_id,
                        TrajectoryEvent::ToolUse {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            tool_name: tc.name.clone(),
                            arguments: tc.arguments.clone(),
                            tool_call_id: tc.id.clone(),
                            parent_tool_call_id: None,
                        },
                    )
                    .await
                    .ok();
            }

            let agent_turn_permission_mode = state.permissions.effective_mode(&session_id.0).await;
            let ask_owned = match &prompter {
                Some(p) if agent_turn_permission_mode.wants_interactive_prompter() => {
                    let overlay = state.permissions.overlay_for(&session_id.0).await;
                    Some((Arc::clone(p), overlay))
                }
                _ => None,
            };
            let ask = ask_owned.as_ref().map(|(p, overlay)| AskResolution {
                base: &state.permissions.base,
                prompter: p.as_ref(),
                overlay: overlay.clone(),
                plan_mode: agent_turn_permission_mode.blocks_mutations(),
            });
            // The same policy gate as the main loop: forbidden calls never reach the executor.
            let (permitted_calls, refused_results) =
                Self::split_policy_refused(state, &response.tool_calls);
            let mut tool_results = Self::execute_tool_calls_with_mcp(
                &state.tool_registry,
                &state.mcp_client_manager,
                &permitted_calls,
                ask.as_ref(),
                agent_turn_permission_mode.skips_permission_checks(),
                Some(&spill),
                ctx.clone(),
                state.default_tool_timeout,
                Self::client_tool_invoker(state, &session_id.0).await,
            )
            .await;
            tool_results.extend(refused_results);
            let tool_results = Self::results_in_call_order(&response.tool_calls, tool_results);

            for result in &tool_results {
                state
                    .session_manager
                    .record_event(
                        session_id,
                        TrajectoryEvent::ToolResult {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            tool_name: result.name.clone(),
                            content: result.content.clone(),
                            is_error: result.is_error,
                            tool_call_id: result.id.clone(),
                            parent_tool_call_id: None,
                        },
                    )
                    .await
                    .ok();
            }

            let mut turn_messages = Self::create_assistant_tool_call_messages(
                &response.text,
                &response.tool_calls,
                response.reasoning_content.as_deref(),
                Self::effective_requires_reasoning_content(state, session_id).await,
                response.provider_replay.as_ref(),
            );
            turn_messages.extend(tool_results.iter().map(Self::create_tool_message));
            state.session_manager.add_messages(session_id, turn_messages).await?;
        }

        Ok(StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: last_text,
            data: serde_json::json!({}),
        })
    }

    /// Executes a shell command and returns stdout + stderr.
    async fn execute_shell_command(
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let command = step.config.get("command").and_then(|v| v.as_str()).ok_or_else(|| {
            AcpServerError::InvalidRequest("shell_command requires 'command'".into())
        })?;

        let args: Vec<String> = step
            .config
            .get("args")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect())
            .unwrap_or_default();

        let cwd = step.config.get("cwd").and_then(|v| v.as_str()).unwrap_or(".");

        let output = tokio::process::Command::new(command)
            .args(&args)
            .current_dir(cwd)
            .output()
            .await
            .map_err(|e| AcpServerError::ToolError(format!("shell command failed: {}", e)))?;

        let success = output.status.success();
        let text = String::from_utf8_lossy(if success { &output.stdout } else { &output.stderr })
            .into_owned();
        let exit_code = output.status.code().unwrap_or(-1);

        Ok(StepOutput {
            step_id: step.id.clone(),
            success,
            text,
            data: serde_json::json!({ "exit_code": exit_code }),
        })
    }

    /// Makes an HTTP request using reqwest.
    async fn execute_http_call(step: &drift_core::workflow::Step) -> AcpServerResult<StepOutput> {
        let url = step
            .config
            .get("url")
            .and_then(|v| v.as_str())
            .ok_or_else(|| AcpServerError::InvalidRequest("http_call requires 'url'".into()))?;

        let method = step.config.get("method").and_then(|v| v.as_str()).unwrap_or("GET");

        let timeout_secs =
            step.config.get("timeout_seconds").and_then(|v| v.as_u64()).unwrap_or(30);

        let mut client_builder =
            reqwest::Client::builder().timeout(Duration::from_secs(timeout_secs));

        if let Some(headers_val) = step.config.get("headers")
            && let Some(headers_obj) = headers_val.as_object()
        {
            let mut headers = reqwest::header::HeaderMap::new();
            for (key, value) in headers_obj {
                if let Some(value_str) = value.as_str() {
                    let header_name =
                        reqwest::header::HeaderName::try_from(key.as_str()).map_err(|e| {
                            AcpServerError::InvalidRequest(format!(
                                "invalid header name '{}': {}",
                                key, e
                            ))
                        })?;
                    let header_value =
                        reqwest::header::HeaderValue::try_from(value_str).map_err(|e| {
                            AcpServerError::InvalidRequest(format!(
                                "invalid header value for '{}': {}",
                                key, e
                            ))
                        })?;
                    headers.insert(header_name, header_value);
                }
            }
            client_builder = client_builder.default_headers(headers);
        }

        let client = client_builder.build().map_err(|e| {
            AcpServerError::ToolError(format!("failed to build HTTP client: {}", e))
        })?;

        let method_upper = method.to_uppercase();
        let mut req = match method_upper.as_str() {
            "GET" => client.get(url),
            "POST" => client.post(url),
            "PUT" => client.put(url),
            "DELETE" => client.delete(url),
            "PATCH" => client.patch(url),
            "HEAD" => client.head(url),
            "OPTIONS" => client.request(reqwest::Method::OPTIONS, url),
            m => {
                return Err(AcpServerError::InvalidRequest(format!(
                    "unsupported HTTP method: {}",
                    m
                )));
            }
        };

        if let Some(body_val) = step.config.get("body") {
            if body_val.is_object() || body_val.is_array() {
                req = req.json(body_val);
            } else if let Some(body_str) = body_val.as_str() {
                req = req.body(body_str.to_string());
            }
        }

        let response = req
            .send()
            .await
            .map_err(|e| AcpServerError::ToolError(format!("http call failed: {}", e)))?;

        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();

        Ok(StepOutput {
            step_id: step.id.clone(),
            success: (200..300).contains(&status),
            text,
            data: serde_json::json!({ "status": status }),
        })
    }

    /// Calls an MCP tool on a connected server.
    async fn execute_mcp_call(
        state: &ServerState,
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let tool_name = step.config.get("tool_name").and_then(|v| v.as_str()).ok_or_else(|| {
            AcpServerError::InvalidRequest("mcp_call requires 'tool_name'".into())
        })?;

        let arguments = step.config.get("arguments").cloned().unwrap_or(serde_json::Value::Null);

        let result = state
            .mcp_client_manager
            .execute_tool(tool_name, arguments)
            .await
            .map_err(|e| AcpServerError::ToolError(format!("MCP call failed: {}", e)))?;

        Ok(StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: result.to_string(),
            data: result,
        })
    }

    /// Spawns an independent ACP agent session for a sub-task.
    async fn execute_acp_session(
        state: &ServerState,
        session_id: &DriftSessionId,
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let prompt = step
            .config
            .get("prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("Complete the assigned task.");

        let system_prompt = step.config.get("system_prompt").and_then(|v| v.as_str());

        let timeout_secs =
            step.config.get("timeout_seconds").and_then(|v| v.as_u64()).unwrap_or(300);

        let prompt = if prompt.trim().is_empty() { "Complete the assigned task." } else { prompt };

        let sub_id = DriftSessionId(format!("sub-{}", uuid::Uuid::new_v4()));
        state
            .session_manager
            .create_session_with_id(&sub_id.0, "ACP Sub-Session".to_string())
            .await;

        let messages = if let Some(sys) = system_prompt {
            Message::builder().system(sys).user(prompt).build()
        } else {
            Message::builder().user(prompt).build()
        };
        for msg in messages {
            state.session_manager.add_message(&sub_id, msg).await.ok();
        }

        let messages = match state.session_manager.get_messages(&sub_id).await {
            Ok(m) => m,
            Err(e) => {
                state.session_manager.delete_session(&sub_id).await.ok();
                return Ok(StepOutput {
                    step_id: step.id.clone(),
                    success: false,
                    text: format!("Failed to retrieve messages: {}", e),
                    data: serde_json::json!({}),
                });
            }
        };

        let ctx = Self::make_session_context(state, &sub_id).await;
        let tool_list = Self::build_llm_tool_list(state, None, ctx).await;
        let tools_option =
            if tool_list.tools.lock().unwrap().is_empty() { None } else { Some(tool_list) };

        let provider = Self::effective_provider(state, session_id).await;
        let provider_result = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
            let mut provider = drift_provider::acquire_generator(&provider).await;
            provider.generate_text_with_tools(messages, tools_option).await
        })
        .await;

        // The sub-session is ephemeral: always remove it before returning so the
        // session manager does not accumulate one entry per sub-task forever.
        let output = match provider_result {
            Ok(Ok(response)) => StepOutput {
                step_id: step.id.clone(),
                success: true,
                text: response.text,
                data: serde_json::json!({}),
            },
            Ok(Err(e)) => StepOutput {
                step_id: step.id.clone(),
                success: false,
                text: format!("Provider error: {}", e),
                data: serde_json::json!({}),
            },
            Err(_) => StepOutput {
                step_id: step.id.clone(),
                success: false,
                text: format!("ACP session timed out after {}s", timeout_secs),
                data: serde_json::json!({ "timeout": true }),
            },
        };

        state.session_manager.delete_session(&sub_id).await.ok();
        Ok(output)
    }

    /// Evaluates termination conditions for the workflow.
    async fn execute_evaluate(
        state: &ServerState,
        session_id: &DriftSessionId,
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let goal_check_prompt = step
            .config
            .get("goal_check_prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("Has the goal been met? Answer YES or NO.");

        let no_tool_calls =
            step.config.get("no_tool_calls").and_then(|v| v.as_bool()).unwrap_or(false);

        let messages = state.session_manager.get_messages(session_id).await?;
        let mut extended_messages = messages.clone();
        extended_messages.push(Message::User(aisdk::core::UserMessage {
            content: goal_check_prompt.to_string(),
            media: Vec::new(),
        }));

        let response = {
            let provider = Self::effective_provider(state, session_id).await;
            let mut provider = drift_provider::acquire_generator(&provider).await;
            if no_tool_calls {
                provider.generate_text(extended_messages).await?
            } else {
                provider.generate_text_with_tools(extended_messages, None).await?
            }
        };

        let goal_met = response.text.starts_with("YES") || response.text.starts_with("yes");

        Ok(StepOutput {
            step_id: step.id.clone(),
            success: true,
            text: response.text,
            data: serde_json::json!({"goal_met": goal_met}),
        })
    }

    /// Executes an inline Drift Script with AI/ACP/stdlib bindings.
    async fn execute_script(
        state: &ServerState,
        step: &drift_core::workflow::Step,
    ) -> AcpServerResult<StepOutput> {
        let source = step.config.get("source").and_then(|v| v.as_str()).ok_or_else(|| {
            AcpServerError::InvalidRequest("script step requires 'source' in config".into())
        })?;

        let stmts = ScriptParser::new()
            .parse(source)
            .map_err(|e| AcpServerError::InvalidRequest(format!("script parse error: {}", e)))?;

        let env = Arc::new(Environment::new());

        // Inject shared ACP binding so scripts can use acp.send() / acp.receive()
        state.acp_binding.inject(&env);

        // Inject workflow binding
        let workflow_ai = DriftScriptAi::builder().with_workflow().build();
        workflow_ai.inject_all(&env);

        let mut interpreter =
            Interpreter::with_env(env).with_source(Some(Arc::new(source.to_string())));
        // `embedded()` (not `new()`): the workflow script runs inside the ACP
        // server's own process, so `os.exit` must error instead of exiting.
        drift_script_stdlib::BindingRegistry::embedded().register_to(&interpreter);

        match interpreter.evaluate(&stmts).await {
            Ok(_) => Ok(StepOutput {
                step_id: step.id.clone(),
                success: true,
                text: "script executed successfully".into(),
                data: serde_json::json!({"executed": true}),
            }),
            Err(e) => Ok(StepOutput {
                step_id: step.id.clone(),
                success: false,
                text: format!("script error: {}", e),
                data: serde_json::json!({"error": e.to_string()}),
            }),
        }
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) mod tests_support;
