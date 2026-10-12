//! ACP Server - Agent Client Protocol Server Implementation
//!
//! Implements the ACP server wiring layer for the Drift AI agent framework,
//! handling stdio transport, prompt requests, and MCP tool registration.

use crate::acp_permission::PermissionRuntime;
use crate::config::CompactionConfig;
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
    create_filtered_tool_list_from_registry,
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
        Self { owner, channel: drift_approval::ChannelId::fresh() }
    }

    pub(crate) fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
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
type ConnectionEntries = Vec<(ConnectionEpoch, ConnectionTo<Client>)>;

#[derive(Clone, Default)]
pub struct ConnectionRegistry {
    inner: Arc<Mutex<HashMap<String, ConnectionEntries>>>,
    /// Who may answer an approval prompt for each session. Kept beside the
    /// connection list because both change at the same moments: a connection
    /// attaching to a session, and a connection closing.
    approvals: crate::acp_permission::ApprovalBrokerHandle,
}

impl ConnectionRegistry {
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
    ) {
        self.approvals.attach(
            &session_id,
            epoch.channel(),
            epoch.owner().map(str::to_string),
            Arc::new(crate::acp_permission::AcpChannel::new(connection.clone())),
        );
        let mut map = self.inner.lock().await;
        let entries = map.entry(session_id).or_default();
        entries.retain(|(existing_epoch, _)| !Arc::ptr_eq(existing_epoch, &epoch));
        entries.push((epoch, connection));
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
            .map(|entries| entries.iter().map(|(_, c)| c.clone()).collect())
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
        map.get(session_id).and_then(|entries| entries.first()).map(|(_, c)| c.clone())
    }

    /// Removes every entry tagged with `epoch`, across every session,
    /// dropping a session's own list entirely once it becomes empty.
    /// Called by `acp_ws` when a WebSocket connection closes, so a
    /// long-lived process doesn't accumulate one zombie `ConnectionTo`
    /// handle per session ever prompted over that connection.
    pub(crate) async fn remove_epoch(&self, epoch: &ConnectionEpoch) {
        // First, so no approval is sent to a connection that is already gone.
        self.approvals.detach(epoch.channel());
        let mut map = self.inner.lock().await;
        let mut removed = 0usize;
        map.retain(|_, entries| {
            let before = entries.len();
            entries.retain(|(entry_epoch, _)| !Arc::ptr_eq(entry_epoch, epoch));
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
    /// `String`) because ACP `provider/set` (`provider_set.rs`) replaces
    /// the active provider -- and therefore its model -- at runtime; without
    /// this, `state.model` would silently go stale after any `provider/set`
    /// call, always reporting the model the server started with rather than
    /// the one actually in use.
    pub model: Arc<tokio::sync::RwLock<String>>,
    /// The last 4 characters of the active provider's API key, for
    /// identifying *which* credential is in use (e.g. distinguishing two
    /// keys for the same provider) without ever exposing the key itself.
    /// `None` when the active provider has no key at all (e.g. a local
    /// Ollama endpoint) or the key is too short to usefully mask. Updated
    /// alongside `model` by ACP `provider/set` for the same staleness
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
    /// Per-session provider overrides installed by ACP `provider/set`
    /// (`provider_set.rs`), keyed by session id. `provider/set` is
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
}

/// One session's `provider/set`-installed override: the swapped-in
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
    /// session whose provider was switched (`provider/set`, or the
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
}

/// Map of session id -> that session's `provider/set` override, if any.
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

/// Builds a compact project layout tree of the current directory for the
/// system prompt, so the LLM knows the file structure without probing.
pub(crate) fn project_layout() -> String {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut lines = vec!["<project_layout>".to_string()];
    if let Ok(entries) = std::fs::read_dir(&cwd) {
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

/// Creates a Text ContentBlock from a string.
pub(crate) fn create_text_content_block(text: String) -> ContentBlock {
    ContentBlock::Text(TextContent::new(text))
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
fn tool_result_text(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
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
    let outcome = run_hooks(hooks, HookEvent::PostToolUse, &result.name, &input).await;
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
    let Some(sink) = sink else { return };
    let acp_call = AcpToolCall::new(acp_tool_call_id(&tc.id, &tc.name), tc.name.clone())
        .kind(map_tool_kind(&tc.name))
        .status(ToolCallStatus::InProgress)
        .raw_input(tc.arguments.clone())
        .meta(tool_call_meta(&tc.name));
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
    let Some(sink) = sink else { return };
    let update = completed_tool_call_update(result, change);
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
    fn apply(&self, result: ToolResult) -> ToolResult {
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
        let pointer = format!(
            "[Tool output too large: {} bytes — saved to {}]\n\
             Use file_read with offset/limit or file_grep to inspect specific parts of this file.",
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
        let provider = DriftProvider::new(provider_config)?;
        let acp_binding = AcpBinding::with_shared(Arc::new(session_manager.clone()));

        let state = ServerState {
            // Hot-swappable wrapper: ACP `provider/set` replaces the inner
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
            default_tool_timeout,
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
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

        Agent
            .builder()
            .name("drift-agent")
            .on_receive_request(
                move |initialize: InitializeRequest, responder, _connection| {
                    let state = state_init.clone();
                    async move {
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
                    async move {
                        Self::handle_new_session(state, new_session, responder, connection, epoch)
                            .await;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |load_session: LoadSessionRequest,
                      responder,
                      connection: ConnectionTo<Client>| {
                    let state = state_load.clone();
                    let epoch = epoch_load.clone();
                    async move {
                        Self::handle_load_session(
                            state,
                            load_session,
                            responder,
                            connection,
                            epoch,
                        )
                        .await;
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
                    async move {
                        Self::handle_resume_session(
                            state,
                            resume_session,
                            responder,
                            connection,
                            epoch,
                        )
                        .await;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |close_session: CloseSessionRequest, responder, _connection| {
                    let state = state_close.clone();
                    async move {
                        Self::handle_close_session(state, close_session, responder).await;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |list_sessions: ListSessionsRequest, responder, _connection| {
                    let state = state_list.clone();
                    async move {
                        Self::handle_list_sessions(state, list_sessions, responder).await;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |delete_session: DeleteSessionRequest, responder, _connection| {
                    let state = state_delete.clone();
                    async move {
                        Self::handle_delete_session(state, delete_session, responder).await;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |set_mode: SetSessionModeRequest, responder, _connection| {
                    let state = state_mode.clone();
                    async move {
                        Self::handle_set_session_mode(state, set_mode, responder).await;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |set_config: SetSessionConfigOptionRequest, responder, _connection| {
                    let state = state_config.clone();
                    async move {
                        Self::handle_set_config_option(state, set_config, responder).await;
                        Ok(())
                    }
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
                move |prompt: PromptRequest, responder, connection: ConnectionTo<Client>| {
                    let state = state_prompt.clone();
                    let epoch = epoch_prompt.clone();
                    async move {
                        // Offload prompt processing to a spawned task so the
                        // dispatch loop stays free to receive `session/cancel`
                        // notifications mid-turn. Handlers run on the single
                        // dispatch task and block all other messages until they
                        // return, so awaiting the prompt here would make
                        // cancellation impossible.
                        let spawn_conn = connection.clone();
                        if let Err(e) = connection.spawn(async move {
                            // Backstop for panics in the pre/post-turn plumbing
                            // (the turn itself has its own catch_unwind):
                            // spawned tasks run on the connection's dispatch
                            // task, so an uncaught panic — or a returned Err —
                            // shuts down the whole server.
                            use futures::FutureExt;
                            let handled =
                                std::panic::AssertUnwindSafe(Self::handle_prompt_request(
                                    state, prompt, responder, spawn_conn, epoch,
                                ))
                                .catch_unwind()
                                .await;
                            if let Err(payload) = handled {
                                error!(
                                    "prompt handler panicked: {}",
                                    panic_message(payload.as_ref())
                                );
                            }
                            Ok::<(), AcpError>(())
                        }) {
                            // The connection is already broken (transport write
                            // failure, e.g. EAGAIN from a full stdout pipe). Log
                            // and return Ok so the dispatch loop stays alive: a
                            // returned Err from a request handler would also shut
                            // down the server.
                            error!(
                                "Failed to spawn prompt handler: connection broken ({e}); \
                                 dropping request"
                            );
                        }
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_notification(
                move |cancel: CancelNotification, _connection| {
                    let state = state_cancel.clone();
                    async move {
                        Self::handle_cancel(state, cancel).await;
                        Ok(())
                    }
                },
                on_receive_notification!(),
            )
            .on_receive_dispatch(
                move |message: Dispatch, _cx: ConnectionTo<Client>| {
                    let state = state_dispatch.clone();
                    async move {
                        match message {
                            // Responses to requests *we* initiated (e.g.
                            // `session/request_permission`) must be forwarded to
                            // the awaiting task; dropping the router cancels its
                            // oneshot and the request fails with "never received".
                            Dispatch::Response(result, router) => router.route_with_result(result),
                            // Extension methods (currently `provider/set`) are
                            // handled by the provider_set module; anything it
                            // doesn't claim is fire-and-forget: erroring on
                            // unhandled requests/notifications breaks session
                            // resume where clients may replay cached dispatches
                            // the server no longer cares about.
                            other => {
                                crate::provider_set::handle_dispatch(&state, other).await;
                                Ok(())
                            }
                        }
                    }
                },
                agent_client_protocol::on_receive_dispatch!(),
            )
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
                        .load_session(true)
                        .session_capabilities(session_capabilities),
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
        let Ok(session) =
            state.session_manager.get_session(&DriftSessionId(session_id.to_string())).await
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
        meta.insert("messageCount".to_string(), serde_json::json!(session.messages.len()));

        // Timestamp of the most recent `Message::User` entry (the last
        // genuine user turn, as opposed to the last message of any kind --
        // an assistant reply or tool result would otherwise usually win and
        // be a less useful "when did the user last actually say something"
        // signal for a client's session picker).
        let last_user_message_at = session
            .messages
            .iter()
            .zip(session.message_times.iter())
            .rev()
            .find(|(m, _)| matches!(m, Message::User(_)))
            .map(|(_, ts)| serde_json::Value::String(ts.to_rfc3339()));
        if let Some(ts) = last_user_message_at {
            meta.insert("lastUserMessageAt".to_string(), ts);
        }
        // Timestamp of the single most recent message of any kind --
        // complements `lastUserMessageAt` with a plain "last activity at
        // all" signal (e.g. a long-running assistant/tool turn still in
        // flight when the client asks).
        if let Some(ts) = session.message_times.last() {
            meta.insert("lastActivityAt".to_string(), serde_json::Value::String(ts.to_rfc3339()));
        }

        meta.insert(
            "effectiveMode".to_string(),
            serde_json::Value::String(
                state.permissions.effective_mode(session_id).await.wire_id().to_string(),
            ),
        );
        meta.insert("tokenUsage".to_string(), serde_json::json!(session.token_usage));
        // This session's own `provider/set` override, if any, else the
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
        meta.insert("model".to_string(), serde_json::Value::String(model));
        meta.insert(
            "apiKeySuffix".to_string(),
            api_key_suffix.map(serde_json::Value::String).unwrap_or(serde_json::Value::Null),
        );

        meta
    }

    /// Sorted tool names for the initialize `_meta.tools` list: built-in
    /// registry tools plus the `server__tool` names of currently-connected
    /// MCP servers. MCP listing failures are logged and skipped.
    async fn initialize_meta_tool_names(state: &ServerState) -> Vec<String> {
        let mut tool_names = state.tool_registry.list();
        match state.mcp_client_manager.list_tools_with_schema().await {
            Ok(mcp_tools) => {
                tool_names.extend(mcp_tools.into_iter().map(|info| info.name));
            }
            Err(e) => {
                tracing::warn!("Failed to list MCP tools for initialize _meta: {}", e);
            }
        }
        tool_names.sort();
        tool_names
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
    ) {
        let messages = match state.session_manager.get_messages(session_id).await {
            Ok(m) => m,
            Err(e) => {
                warn!("Failed to load messages to replay for session {}: {}", session_id.0, e);
                return;
            }
        };

        let acp_session_id: SessionId = session_id.0.clone().into();
        let send = |update: SessionUpdate| {
            let notification = SessionNotification::new(acp_session_id.clone(), update);
            if let Err(e) = connection.send_notification(notification) {
                warn!("Failed to replay a session/update for session {}: {}", session_id.0, e);
            }
        };

        // File changes persisted when the calls ran, keyed by tool-call id, so a
        // reloaded session shows the same diffs the live one did. Loaded once; a
        // missing or damaged file just means replay without diffs.
        let mut changes: std::collections::HashMap<String, drift_tools::ChangeReport> = state
            .session_manager
            .load_changes(session_id)
            .await
            .iter()
            .filter_map(crate::tool_diff::from_record)
            .collect();

        for message in &messages {
            match StoredMessage::from(message) {
                StoredMessage::System { .. } => {}
                StoredMessage::User { content } => {
                    send(SessionUpdate::UserMessageChunk(ContentChunk::new(
                        create_text_content_block(content),
                    )));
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
                StoredMessage::ReasonedToolCall { text, reasoning, tool_calls } => {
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
                    let (status, content_value) = match error {
                        Some(err_text) => {
                            (ToolCallStatus::Failed, serde_json::json!({ "error": err_text }))
                        }
                        None => (ToolCallStatus::Completed, output),
                    };
                    let acp_id = acp_tool_call_id(&Some(tool_call_id), &tool_name);
                    // A failed call changed nothing, whatever may be on file.
                    let change = changes
                        .remove(acp_id.0.as_ref())
                        .filter(|_| status != ToolCallStatus::Failed);
                    let mut content = Vec::with_capacity(2);
                    if let Some(diff) = change.as_ref().and_then(crate::tool_diff::diff_content) {
                        content.push(diff);
                    }
                    content.push(ToolCallContent::Content(AcpContent::new(
                        create_text_content_block(tool_result_text(&content_value)),
                    )));
                    let fields = ToolCallUpdateFields::new()
                        .status(status)
                        .title(tool_name.clone())
                        .content(content)
                        .raw_output(content_value);
                    let mut meta = tool_call_meta(&tool_name);
                    if let Some(extra) = change.as_ref().and_then(crate::tool_diff::diff_meta) {
                        meta.extend(extra);
                    }
                    let update = ToolCallUpdate::new(acp_id, fields).meta(meta);
                    send(SessionUpdate::ToolCallUpdate(update));
                }
            }
        }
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
        let acp_call = AcpToolCall::new(
            acp_tool_call_id(&Some(tool_call_id.to_string()), tool_name),
            tool_name.to_string(),
        )
        .kind(map_tool_kind(tool_name))
        .status(ToolCallStatus::InProgress)
        .raw_input(input)
        .meta(tool_call_meta(tool_name));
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
        let cwd = Self::resolve_new_session_cwd(&req.cwd);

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
        let full_system_prompt = Self::build_default_system_prompt(&state).await;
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

        run_session_start_hook(&state.hooks, &DriftSessionId(session.id.0.clone()), "new").await;

        let mode_state = Self::build_session_mode_state(&state, &session.id.0).await;
        let acp_session_id: SessionId = session.id.0.clone().into();
        let _ = responder
            .respond(NewSessionResponse::new(acp_session_id.clone()).modes(Some(mode_state)));
        Self::advertise_commands(&connection, acp_session_id);
    }

    /// Ensures a session exists in memory: restores it from disk if persisted,
    /// otherwise creates a fresh session so the client can continue.
    async fn ensure_session(state: &ServerState, raw_id: &str) {
        let session_id = DriftSessionId(raw_id.to_string());

        if state.session_manager.session_exists(&session_id).await {
            Self::ensure_system_message(state, &session_id).await;
            return;
        }

        // Try restoring from disk; if not found, create a fresh session.
        if state.session_manager.restore_session(&session_id).await.is_some() {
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
                state.system_prompt,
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
    async fn build_default_system_prompt(state: &ServerState) -> String {
        let memory_text = state.memory.as_layered_prompt().await;
        let layout = project_layout();
        format!(
            "{}\n\n{layout}{}",
            state.system_prompt,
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

        if !Self::session_loadable(&state, &raw_id).await {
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
        state.connections.insert(raw_id.clone(), epoch, connection.clone()).await;

        let mode_state = Self::build_session_mode_state(&state, &raw_id).await;
        let meta = Self::build_session_metadata_meta(&state, &raw_id).await;
        let _ =
            responder.respond(LoadSessionResponse::new().modes(Some(mode_state)).meta(Some(meta)));
        Self::advertise_commands(&connection, req.session_id.clone());

        // Per ACP `session/load` semantics: stream the entire (not-yet-
        // compacted) conversation history back to the client via
        // notifications. `session/resume` deliberately does not do this --
        // see `replay_session_history`'s doc comment.
        let session_id = DriftSessionId(raw_id);
        Self::replay_session_history(&state, &session_id, &connection).await;
    }

    /// Returns whether a session with `raw_id` can be loaded: it is already in
    /// memory, or it could be restored from disk. Restoring brings it into
    /// memory as a side effect, but an unknown ID is never created here — that
    /// is what distinguishes `session/load` from the create-if-absent paths.
    async fn session_loadable(state: &ServerState, raw_id: &str) -> bool {
        let session_id = DriftSessionId(raw_id.to_string());
        state.session_manager.session_exists(&session_id).await
            || state.session_manager.restore_session(&session_id).await.is_some()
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
        Self::ensure_session(&state, &raw_id).await;
        // Register this connection for live `session/update` fan-out --
        // see `handle_load_session`'s matching comment for why a
        // resume-only client (never sending its own `session/prompt`) must
        // still be attached to receive another connection's live turns.
        state.connections.insert(raw_id.clone(), epoch, connection.clone()).await;
        let mode_state = Self::build_session_mode_state(&state, &raw_id).await;
        let meta = Self::build_session_metadata_meta(&state, &raw_id).await;
        let _ = responder
            .respond(ResumeSessionResponse::new().modes(Some(mode_state)).meta(Some(meta)));
        Self::advertise_commands(&connection, req.session_id.clone());
    }

    /// Handles session close request — persists final state and removes from memory.
    async fn handle_close_session(
        state: ServerState,
        req: CloseSessionRequest,
        responder: agent_client_protocol::Responder<CloseSessionResponse>,
    ) {
        let session_id = DriftSessionId(req.session_id.0.to_string());
        run_session_end_hook(&state.hooks, &session_id, "close").await;
        if let Err(e) = state.session_manager.close_session(&session_id).await {
            tracing::warn!("Failed to close session {}: {}", session_id.0, e);
        }
        state.permissions.remove(&session_id.0).await;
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
        let entries_result = state.session_manager.list_all_persisted_session_entries().await;
        let sessions = match entries_result {
            Ok(entries) => {
                let mut infos = Vec::with_capacity(entries.len());
                for entry in entries {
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
                    meta.insert(
                        "effectiveMode".to_string(),
                        serde_json::Value::String(effective_mode),
                    );

                    let session_id: SessionId = entry.metadata.id.into();
                    infos.push(
                        SessionInfo::new(session_id, session_cwd)
                            .title(entry.metadata.name)
                            .updated_at(updated_at)
                            .meta(Some(meta)),
                    );
                }
                infos
            }
            Err(e) => {
                tracing::warn!("Failed to list persisted sessions: {}", e);
                Vec::new()
            }
        };
        let _ = responder.respond(ListSessionsResponse::new(sessions));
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
        run_session_end_hook(&state.hooks, &session_id, "delete").await;
        if let Some(token) = state.cancellations.lock().await.get(&session_id.0) {
            token.cancel();
        }
        state.permissions.remove(&session_id.0).await;
        state.connections.approvals().forget(&session_id.0);
        state.provider_overrides.lock().await.remove(&session_id.0);
        match state.session_manager.delete_persisted_session(&session_id).await {
            Ok(()) => {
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

        if config_id == Self::SYSTEM_PROMPT_CONFIG_ID {
            let effective_prompt = if value.trim().is_empty() {
                info!(
                    "Reverting session {} to the built-in system prompt (blank value)",
                    session_id.0
                );
                Self::build_default_system_prompt(&state).await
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
        if let Some(token) = state.cancellations.lock().await.get(&sid) {
            token.cancel();
        }
    }

    async fn handle_prompt_request(
        state: ServerState,
        req: PromptRequest,
        responder: agent_client_protocol::Responder<PromptResponse>,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
    ) {
        let raw_id: String = req.session_id.0.to_string();
        debug!("Received prompt request for session: {}", raw_id);

        let session_id = DriftSessionId(raw_id.clone());

        // Remember this connection for the session so a background task
        // started outside this handler's scope (schedule_wakeup's deferred
        // re-prompt) can still reach the client once it fires. Tagged with
        // this connection's epoch so `acp_ws` can remove exactly its own
        // entries once the WebSocket connection closes, without disturbing
        // one a newer connection may have since inserted for the same
        // session id (see [`ConnectionRegistry`]'s doc comment).
        state.connections.insert(raw_id.clone(), epoch, connection.clone()).await;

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

        // Restore existing session from disk, or create new one
        if !state.session_manager.session_exists(&session_id).await {
            // Try restoring from persisted messages first
            let restored = state.session_manager.restore_session(&session_id).await;
            if restored.is_none() {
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
                let layout = project_layout();
                let full = format!("{}\n\n{layout}", state.system_prompt);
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
        // Client-attached media (e.g. a pasted screenshot): collected once,
        // up front, and carried through to the real user message below
        // regardless of which text-resolution branch (plain prompt vs.
        // `/skill:`/`/cmd:`/`/agent:`) ends up supplying the final prompt
        // text — an attached image is part of the turn's input either way,
        // not tied to which text path produced the accompanying words.
        let prompt_media = extract_media_from_prompt(&req.prompt);
        let mut plugin_prompt_override: Option<String> = None;
        if let Some(parsed) = crate::plugin_invoke::parse(&raw_prompt_text) {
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
        if plugin_prompt_override.is_none()
            && let Some(parsed) = crate::slash::parse_slash(&raw_prompt_text)
        {
            let reply = match parsed {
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
            broadcast_session_update(
                &state,
                &raw_id,
                SessionUpdate::AgentMessageChunk(ContentChunk::new(create_text_content_block(
                    reply,
                ))),
            )
            .await;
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
        if plugin_prompt_override.is_none()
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

            // Preempt any turn already in flight for this session, exactly
            // as a real `session/prompt` turn does below -- a `!<command>`
            // is just as much a "the user wants this now" signal as a fresh
            // prompt.
            if let Some(old_token) = state.cancellations.lock().await.get(&session_id.0) {
                old_token.cancel();
            }
            let cancel_token = CancelToken::default();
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
        let user_text = plugin_prompt_override.unwrap_or(raw_prompt_text);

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
        let (stream_sink, stream_handle) = if state.stream {
            let (sd_tx, mut sd_rx) =
                tokio::sync::mpsc::unbounded_channel::<drift_provider::StreamDelta>();
            let stream_state = state.clone();
            let stream_raw_id = raw_id.clone();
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
        };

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

        // Preempt any turn already running for this session (an overlapping
        // or retried `session/prompt`, or a `schedule_wakeup` re-entry that
        // hasn't finished yet): cancel it exactly as a `session/cancel`
        // notification would. Two turns racing the same session's message
        // history otherwise interleave their reads/writes into what is
        // effectively a forked, incoherent conversation -- there is
        // deliberately no queuing or rejection here, since a fresh prompt is
        // a clear signal the user wants to redirect the agent now, not once
        // whatever it was doing finishes.
        if let Some(old_token) = state.cancellations.lock().await.get(&session_id.0) {
            old_token.cancel();
        }

        // Register a cancellation token so a `session/cancel` notification can
        // abort this turn. Removed in the cleanup below once the turn settles.
        let cancel_token = CancelToken::default();
        state.cancellations.lock().await.insert(session_id.0.clone(), cancel_token.clone());

        // Acquire this session's turn guard and hold it for this turn's
        // entire body (released via `drop(turn_guard)` in the cleanup below).
        // Cancelling the preempted turn above only signals its `select!` to
        // resolve -- its in-flight history mutation (if any) still runs
        // synchronously to completion first (see `SessionManager::
        // add_messages`'s doc for why that's safe to let finish rather than
        // abort mid-write), and its cleanup still needs to remove its own
        // registry entries, including dropping *its* turn guard. Blocking
        // here until that guard is free guarantees this turn never starts
        // touching the session until the preempted one has fully unwound.
        let turn_lock = state.session_manager.turn_guard(&session_id).await;
        let turn_guard = turn_lock.lock().await;

        // Append this prompt's user message only now, *inside* the turn
        // guard. Appending it earlier (before the lock) let a prompt that had
        // to wait for an un-preemptible in-flight turn (a `schedule_wakeup`
        // re-entry holds the guard but registers no cancel token) wedge its
        // user message mid-history; the old turn then kept appending after
        // it and ended on its own assistant text, so when this turn finally
        // started, the history's last message was `assistant` — which
        // Anthropic rejects with "This model does not support assistant
        // message prefill. The conversation must end with a user message."
        // Inside the guard, this message is guaranteed to be the history's
        // tail when generation begins.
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
            match state.session_manager.get_session(&session_id).await {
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

        // Catch panics at the turn boundary: handlers run on the connection's
        // single dispatch task (`connection.spawn` is not `tokio::spawn`), so
        // an uncaught panic here unwinds through the whole JSON-RPC loop and
        // exits the process. Tool `execute` panics are already contained by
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

        // Turn settled (or was cancelled) — deregister the token and release
        // the turn guard so a preempting or subsequent `session/prompt` for
        // this session can proceed. Guarded removal: if a preempting turn
        // already replaced the registry entry with *its* token, leave it.
        remove_cancel_token_if_same(&state.cancellations, &session_id.0, &cancel_token).await;
        drop(turn_guard);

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

        match result {
            None => {
                info!("Prompt turn for session {} cancelled by client", session_id.0);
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
        loop {
            // Opt-in per-request window (`/nudge plan-not-empty:<sec>`): while
            // the plan has open items, a generation that returns nothing within
            // the window is cancelled (dropping the timed-out future aborts the
            // in-flight request) and the configured prompt is sent as a fresh
            // query instead. The window re-arms on every iteration with no
            // retry cap, matching the other nudge conditions, and while armed
            // it takes precedence over `turn_timeout` for the wrapped call.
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
                match tokio::time::timeout(
                    window,
                    Self::generate_with_compaction(&state, session_id, &stream_sink, &usage_sink),
                )
                .await
                {
                    Ok(result) => {
                        consecutive_timeouts = 0;
                        result
                    }
                    Err(_) => {
                        tracing::warn!(
                            "LLM generation for session {} produced no response within {:?}; \
                             cancelling it and re-prompting with the plan-not-empty nudge",
                            session_id.0,
                            window
                        );
                        state
                            .session_manager
                            .add_message(session_id, Message::User(prompt.into()))
                            .await?;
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

            // HTTP 429 (rate limited / overloaded) handling. The 429 detail is
            // always surfaced to the user — nudge or not — because the raw
            // error would otherwise only show up as a generic turn failure.
            // Retrying is opt-in via `/nudge {429} <prompt>`: drift backs off
            // exponentially (1s, 2s, then a 4s cap), re-sends the configured
            // prompt, and re-queries. Any completed generation resets the
            // backoff counter.
            let response = match result {
                Ok(resp) => {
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
                            continue; // re-query the LLM
                        }
                        None => return Err(err),
                    }
                }
            };

            // Accumulate per-turn token usage into the session and emit a
            // UsageUpdate notification. No-op when usage is absent.
            if let Some(usage) = &response.usage {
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

                Self::send_usage_update(
                    &state,
                    session_id,
                    usage,
                    response.model_used.as_deref(),
                    &usage_sink,
                )
                .await;
            }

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
            let (special_calls, normal_calls): (Vec<ToolCall>, Vec<ToolCall>) =
                permitted_calls.into_iter().partition(|tc| drift_tools::is_special_tool(&tc.name));

            if special_calls.is_empty() && normal_calls.is_empty() && refused_calls == 0 {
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
                    continue; // re-query the LLM per the hook's request
                }

                // A response with no text, no reasoning, no tool calls AND no
                // usage almost certainly means the provider stream produced
                // zero parseable events (e.g. an SSE framing mismatch) — a
                // genuine empty reply still carries usage from the provider.
                // Surface it as an error instead of silently recording an
                // empty assistant turn.
                if response.text.is_empty()
                    && response.reasoning_content.is_none()
                    && response.usage.is_none()
                {
                    tracing::warn!(
                        "Provider returned a completely empty response for session {} \
                         (no text, reasoning, tool calls, or usage); treating as a \
                         provider/stream parse failure",
                        session_id.0
                    );
                    return Err(AcpServerError::ProviderError(
                        drift_provider::DriftProviderError::InitializationError(
                            "provider returned an empty response (no content or usage); \
                             this usually indicates a streaming/parse failure"
                                .to_string(),
                        ),
                    ));
                }

                // Usage present but every content field empty: not necessarily
                // an error (a legitimately terse reply is possible), but worth
                // a breadcrumb for diagnosing silent-empty-turn reports.
                if response.text.is_empty() && response.reasoning_content.is_none() {
                    tracing::warn!(
                        "Provider returned an empty-content response with usage for session {} \
                         (no text or reasoning; usage: {:?}); recording as-is",
                        session_id.0,
                        response.usage
                    );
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
            for tc in &special_calls {
                let result = Self::execute_special_tool(
                    &state,
                    session_id,
                    &user_prompter,
                    &usage_sink,
                    ask_for_special.as_ref(),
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
            let tool_results: Vec<ToolResult> =
                ordered_results.into_iter().map(|r| spill.apply(r)).collect();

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
    fn claim_file_change(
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
    fn policy_refusal(state: &ServerState, tool: &str) -> Option<String> {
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
        match tc.name.as_str() {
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
                        let (task_id, cancel_token, _progress) = state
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
                            Some(WakeupTaskRegistration { task_id: task_id.clone(), cancel_token }),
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
                let default_system_prompt = Self::build_default_system_prompt(state).await;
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
                // since that's a separate, session-scoped `provider/set`
                // concern the delegate tool has no need to duplicate.
                if let Some(name) = &provider_name {
                    let config = match state.config.build_provider_config_for_named_provider(
                        name,
                        None,
                        None,
                        None,
                        &[],
                    ) {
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
    /// - Otherwise registers its own cancel token so a `session/prompt`
    ///   arriving once this follow-up turn has already started can still
    ///   preempt it exactly like any other turn.
    ///
    /// `delay` staggers the very start of this call (typically zero, but see
    /// `spawn_delegate`'s multi-delegation stagger) -- purely a convenience
    /// so callers don't need their own separate `tokio::time::sleep` before
    /// calling this.
    fn spawn_followup_turn(state: ServerState, session_id: DriftSessionId, delay: Duration) {
        tokio::spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }

            let turn_lock = state.session_manager.turn_guard(&session_id).await;
            let turn_guard = turn_lock.lock().await;

            let cancel_token = CancelToken::default();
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

            // Wait for this session's turn guard before touching its history
            // at all (not just before running the loop below): a
            // `schedule_wakeup` re-entry is not a fresh user action like a
            // `session/prompt` (which does preempt an in-flight turn in
            // `handle_prompt_request`) -- if the user is actively
            // interacting with the session right now, injecting this
            // background prompt mid-turn would land confusingly in the
            // middle of an unrelated live conversation. Waiting for the
            // guard means the injection and the loop that consumes it both
            // happen only once any foreground turn has finished.
            let turn_lock = state.session_manager.turn_guard(&session_id).await;
            let turn_guard = turn_lock.lock().await;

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
            let cancel_token = CancelToken::default();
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
                            "preempted by an incoming prompt"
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
                            "preempted by an incoming prompt".to_string()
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
                .add_message(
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
                    .add_message(&parent_session_id, Message::User(final_summary.clone().into()))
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
            state.session_manager.get_session(session_id).await.ok().and_then(|s| s.cwd);
        let cwd = session_cwd.unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        });
        SessionContext {
            session_id: session_id.clone(),
            session_dir,
            cwd,
            session_manager: Some(state.session_manager.clone()),
        }
    }

    /// Resolves the provider `session_id` should actually generate with:
    /// its own `provider/set` override (see [`ProviderOverrides`]) if one
    /// was installed, otherwise the server's startup default
    /// (`state.provider`). Every text-generation call site must resolve
    /// through this rather than reading `state.provider` directly, so a
    /// `provider/set` for one session never affects any other session's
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

    /// Resolves whether `session_id`'s CURRENTLY EFFECTIVE provider requires
    /// the `reasoning_content` field on replayed assistant messages (see
    /// [`SessionProviderOverride::requires_reasoning_content`]'s doc for why
    /// this can't just be [`ServerState::requires_reasoning_content_field`]
    /// unconditionally): a session's own override, if one was installed via
    /// `provider/set` or the `delegate` tool's `provider` argument, wins;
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
    async fn execute_tool_calls_with_hooks(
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
                let pre_outcome = run_hooks(
                    hooks,
                    HookEvent::PreToolUse,
                    &tool_call.name,
                    &pre_tool_use_input(&session_context, &tool_call.name, &args, &tool_call.id),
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
                    let result = tokio::time::timeout(
                        call_timeout,
                        tokio::task::spawn_blocking(move || {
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
            handles.push((idx, tool_call.name.clone(), tool_call.id.clone(), handle));
        }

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
        let use_simple_shape = !has_reasoning && !requires_reasoning_content;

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
        vec![Message::Assistant(aisdk::core::AssistantMessage {
            content: LanguageModelResponseContentType::ReasonedResponse {
                reasoning: reasoning_content.unwrap_or_default().to_string(),
                text: text.to_string(),
                tool_calls: tool_calls.iter().map(to_info).collect(),
                extensions: aisdk::extensions::Extensions::default(),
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

        let totals = match state.session_manager.get_session(session_id).await {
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
        let mut tool_list = create_filtered_tool_list_from_registry(
            &state.tool_registry,
            filter,
            session_context,
            bypass,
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

    pub(crate) async fn generate_with_compaction(
        state: &ServerState,
        session_id: &DriftSessionId,
        stream_sink: &Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
        usage_sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) -> AcpServerResult<drift_provider::GenerateResponse> {
        Self::maybe_proactively_compact(state, session_id, usage_sink).await;

        let ctx = Self::make_session_context(state, session_id).await;
        let tool_list = Self::build_llm_tool_list(state, None, ctx).await;
        let mut messages = state.session_manager.get_messages(session_id).await?;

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
        if !state.compaction.auto_compact || state.context_window == 0 {
            return;
        }
        let last_context_tokens = match state.session_manager.get_session(session_id).await {
            Ok(s) => s.last_context_tokens,
            Err(_) => return,
        };
        let ratio = last_context_tokens as f32 / state.context_window as f32;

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
            let outcome = run_hooks(&state.hooks, HookEvent::PreCompact, "", &input).await;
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
            let mut provider = provider.lock().await;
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
            run_hooks(&state.hooks, HookEvent::PostCompact, "", &input).await;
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
                        let (delta_type, content) = match &delta {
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

        let result = Self::call_provider(state, session_id, messages, tool_list, &interposer).await;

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
    /// `provider/set` override if one is installed, else the server's
    /// startup default.
    async fn call_provider(
        state: &ServerState,
        session_id: &DriftSessionId,
        messages: aisdk::core::messages::Messages,
        tool_list: aisdk::core::tools::ToolList,
        stream_sink: &Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
    ) -> drift_provider::DriftProviderResult<drift_provider::GenerateResponse> {
        // Computed before acquiring the provider lock below -- pure
        // in-memory string building over the (already-registered) tool
        // list, no I/O and no lock of its own -- so it never contends with
        // whatever else might be waiting on that lock.
        let tool_docs = state.tool_registry.generate_tool_documentation();
        let provider = Self::effective_provider(state, session_id).await;
        let mut provider = provider.lock().await;
        // Synced here, at the same lock acquisition generation itself
        // needs, rather than via a separate standalone
        // `provider.lock().await` earlier in the turn (the previous
        // behavior of `ensure_system_message` and the session-creation
        // paths): that earlier acquisition contended for the *same* mutex
        // an already-running turn holds for its entire LLM HTTP
        // round-trip, which made every subsequent `session/prompt` --
        // including slash commands, e.g. `/delegate`, which never reach
        // this function at all -- visibly stall until the in-flight
        // generation completed, even though only the actual generation
        // itself needs this lock.
        provider.set_tool_documentation(tool_docs);
        match stream_sink {
            Some(sink) => {
                provider
                    .generate_text_with_tools_streaming(messages, Some(tool_list), sink.clone())
                    .await
            }
            None => provider.generate_text_with_tools(messages, Some(tool_list)).await,
        }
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
                let tool_docs = state.tool_registry.generate_tool_documentation();
                let provider = Self::effective_provider(state, session_id).await;
                let mut provider = provider.lock().await;
                provider.set_tool_documentation(tool_docs);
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

        let tool_docs = state.tool_registry.generate_tool_documentation();
        let provider = Self::effective_provider(state, session_id).await;
        let provider_result = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
            let mut provider = provider.lock().await;
            provider.set_tool_documentation(tool_docs);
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
            let mut provider = provider.lock().await;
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

/// A small ready-made [`ServerState`] with a scripted provider, for tests of
/// things built on top of the server (see `agent_link`).
#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    pub(crate) fn state() -> ServerState {
        let provider: Arc<Mutex<dyn TextGenerator>> =
            Arc::new(Mutex::new(drift_provider::MockProvider::new(vec![
                drift_provider::GenerateResponse {
                    text: "ok".to_string(),
                    tool_calls: vec![],
                    tool_results: vec![],
                    is_finished: true,
                    reasoning_content: None,
                    usage: None,
                    model_used: None,
                },
            ])));
        let session_manager = SessionManager::new();
        ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::new(session_manager),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: Arc::new(crate::config::DriftConfig::default()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use aisdk::core::messages::Messages;
    use aisdk::core::tools::ToolList;
    use async_trait::async_trait;
    use drift_provider::{
        DriftProviderError, DriftProviderResult, GenerateResponse, MockProvider,
        create_tool_list_from_registry,
    };
    use drift_tools::Tool as DriftTool;
    use serde_json::Value;
    use serde_json::json;
    use std::error::Error;
    use std::future::Future;
    use std::pin::Pin;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    struct MockTool;

    impl DriftTool for MockTool {
        fn name(&self) -> &str {
            "mock_tool"
        }

        fn description(&self) -> &str {
            "A mock tool for testing"
        }

        fn execute(
            &self,
            input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({
                "result": "success",
                "input": input
            }))
        }
    }

    fn make_session_manager() -> SessionManager {
        SessionManager::new()
    }

    fn make_acp_binding() -> AcpBinding {
        AcpBinding::new(make_session_manager())
    }

    /// Provider mock that pops a queued result on every generate call. Main
    /// turns and the summarization call all draw from the same queue in order.
    struct QueueProvider {
        results:
            std::sync::Mutex<std::collections::VecDeque<DriftProviderResult<GenerateResponse>>>,
    }

    #[async_trait]
    impl TextGenerator for QueueProvider {
        async fn generate_text(
            &mut self,
            _messages: Messages,
        ) -> DriftProviderResult<GenerateResponse> {
            self.results.lock().unwrap().pop_front().expect("queue empty (generate_text)")
        }
        async fn generate_text_with_tools(
            &mut self,
            _messages: Messages,
            _tools: Option<ToolList>,
        ) -> DriftProviderResult<GenerateResponse> {
            self.results.lock().unwrap().pop_front().expect("queue empty (with_tools)")
        }
    }

    /// Provider mock whose queued results each wait a (virtual-time) delay
    /// before resolving, simulating a request that hangs in flight. The item
    /// is popped before the wait, so a cancelled call still consumes it.
    struct DelayedQueueProvider {
        results: std::sync::Mutex<
            std::collections::VecDeque<(Duration, DriftProviderResult<GenerateResponse>)>,
        >,
    }

    #[async_trait]
    impl TextGenerator for DelayedQueueProvider {
        async fn generate_text(
            &mut self,
            _messages: Messages,
        ) -> DriftProviderResult<GenerateResponse> {
            let (delay, result) =
                self.results.lock().unwrap().pop_front().expect("queue empty (generate_text)");
            tokio::time::sleep(delay).await;
            result
        }
        async fn generate_text_with_tools(
            &mut self,
            _messages: Messages,
            _tools: Option<ToolList>,
        ) -> DriftProviderResult<GenerateResponse> {
            let (delay, result) =
                self.results.lock().unwrap().pop_front().expect("queue empty (with_tools)");
            tokio::time::sleep(delay).await;
            result
        }
    }

    fn overflow_err() -> DriftProviderError {
        DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "maximum context length exceeded".to_string(),
            status_code: Some(reqwest::StatusCode::BAD_REQUEST),
        })
    }

    fn rate_limit_err() -> DriftProviderError {
        DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "rate limit exceeded, please slow down".to_string(),
            status_code: Some(reqwest::StatusCode::TOO_MANY_REQUESTS),
        })
    }

    /// Drains the notification channel, returning the text of every
    /// `AgentThoughtChunk` (the shape used by drift's client-visible notices).
    fn drain_thought_texts(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<SessionNotification>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(n) = rx.try_recv() {
            if let SessionUpdate::AgentThoughtChunk(chunk) = n.update
                && let ContentBlock::Text(t) = chunk.content
            {
                out.push(t.text);
            }
        }
        out
    }

    fn ok_text(s: &str) -> GenerateResponse {
        GenerateResponse { text: s.to_string(), ..Default::default() }
    }

    /// A provider failure must reach the turn caller with its concrete message
    /// intact — the chat REPL prints it and the ACP handler forwards it to the
    /// client, so any rewriting here would hide the actual cause from the user.
    #[tokio::test]
    async fn provider_error_propagates_verbatim() {
        let concrete = "the model exhausted its max_tokens budget before producing any \
                        visible output (3997 reasoning characters were generated)";
        let mut q = std::collections::VecDeque::new();
        q.push_back(Err(DriftProviderError::MaxTokensNoOutput(concrete.to_string())));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        session_manager.add_message(&sid, Message::User("hi".into())).await.unwrap();
        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: false,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let err = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None)
            .await
            .expect_err("provider failure must end the turn with an error");
        let msg = err.to_string();
        assert!(msg.contains(concrete), "concrete cause must survive, got: {msg}");

        // A failed turn must not leave a half-written assistant message behind.
        let messages = session_manager.get_messages(&sid).await.unwrap();
        assert!(
            !messages.iter().any(|m| matches!(m, Message::Assistant(_))),
            "no assistant message may be recorded for a failed turn"
        );
    }

    #[tokio::test]
    async fn compaction_recovers_and_persists_summary() {
        use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
        use drift_core::compaction::COMPACTION_MARKER;

        // Queue: turn fails (overflow) -> summarization OK -> retry OK.
        let mut q = std::collections::VecDeque::new();
        q.push_back(Err(overflow_err()));
        q.push_back(Ok(ok_text("SUMMARY OF EARLIER MESSAGES")));
        q.push_back(Ok(ok_text("final answer")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        for m in [
            Message::System(SystemMessage::new("sys")),
            Message::User(UserMessage::new("u1")),
            Message::Assistant(AssistantMessage::from("a1".to_string())),
            Message::User(UserMessage::new("u2")),
            Message::Assistant(AssistantMessage::from("a2".to_string())),
            Message::User(UserMessage::new("u3")),
        ] {
            session_manager.add_message(&sid, m).await.unwrap();
        }
        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: true,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let out =
            AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
        assert_eq!(out, "final answer");

        let after = session_manager.get_messages(&sid).await.unwrap();
        // The summary carries a detectable marker so future turns can recognize it.
        assert!(
            after
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER))),
            "a detectable summary message must be present"
        );
        // Compaction drops the summarized originals from persisted history.
        let originals_gone = !after.iter().any(|m| {
            matches!(
                m,
                Message::User(u) if u.content == "u1" || u.content == "u2"
            )
        });
        assert!(originals_gone, "summarized originals must be dropped from history");
    }

    #[tokio::test]
    async fn compact_once_preserves_uncompactable_message() {
        use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
        use drift_core::compaction::COMPACTION_MARKER;

        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(ok_text("SUMMARY OF EARLIER MESSAGES")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        for m in [
            Message::System(SystemMessage::new("sys")),
            Message::User(UserMessage::new("u1")),
            Message::Assistant(AssistantMessage::from("a1".to_string())),
            Message::User(UserMessage::new("u2")),
            Message::Assistant(AssistantMessage::from("a2".to_string())),
            Message::User(UserMessage::new("u3")),
            Message::Assistant(AssistantMessage::from("a3".to_string())),
        ] {
            session_manager.add_message(&sid, m).await.unwrap();
        }
        // Protect the "a1" assistant message at absolute index 2.
        session_manager.set_message_compactable(&sid, 2, false).await.unwrap();

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: true,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let n = AcpServer::compact_once(&state, &sid, 2, &None).await.unwrap();
        assert!(n > 0, "expected some messages to be summarized");

        let after = session_manager.get_messages(&sid).await.unwrap();
        // The protected middle message survives verbatim.
        assert!(
            after.iter().any(|m| matches!(m, Message::Assistant(a)
                if matches!(&a.content, LanguageModelResponseContentType::Text(t) if t == "a1"))),
            "protected message must survive compaction"
        );
        // A detectable summary marker replaces the summarized originals.
        assert!(
            after
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER))),
            "a detectable summary message must be present"
        );
        // Other summarized middle originals are gone.
        assert!(
            !after
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content == "u1" || u.content == "u2")),
            "summarized originals must be dropped"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn compact_once_preserves_a_message_appended_during_summarization() {
        // Reproduces the bug this test guards against: a message appended
        // to the session (e.g. a concurrent web_crawl completion, which runs
        // outside any turn and thus outside the turn lock) while
        // `compact_once`'s summarization call to the LLM is still in flight
        // must survive, not be silently dropped by an overwrite based on the
        // pre-summarization snapshot.
        use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
        use drift_core::compaction::COMPACTION_MARKER;

        let mut q = std::collections::VecDeque::new();
        q.push_back((Duration::from_secs(5), Ok(ok_text("SUMMARY OF EARLIER MESSAGES"))));
        let provider = DelayedQueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        for m in [
            Message::System(SystemMessage::new("sys")),
            Message::User(UserMessage::new("u1")),
            Message::Assistant(AssistantMessage::from("a1".to_string())),
            Message::User(UserMessage::new("u2")),
            Message::Assistant(AssistantMessage::from("a2".to_string())),
            Message::User(UserMessage::new("u3")),
        ] {
            session_manager.add_message(&sid, m).await.unwrap();
        }

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: true,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let compact_sid = sid.clone();
        let compact_handle = tokio::spawn(async move {
            AcpServer::compact_once(&state, &compact_sid, 2, &None).await.unwrap()
        });

        // Let the summarization call start (and register its virtual-time
        // sleep) before injecting the concurrent append.
        tokio::task::yield_now().await;
        session_manager
            .add_message(&sid, Message::User(UserMessage::new("concurrent-during-summarize")))
            .await
            .unwrap();

        // Advance virtual time so the provider's 5s delay resolves.
        tokio::time::advance(Duration::from_secs(6)).await;
        let n = compact_handle.await.unwrap();
        assert!(n > 0, "expected some messages to be summarized");

        let after = session_manager.get_messages(&sid).await.unwrap();
        assert!(
            after.iter().any(
                |m| matches!(m, Message::User(u) if u.content == "concurrent-during-summarize")
            ),
            "a message appended during summarization must survive, not be silently dropped: {after:?}"
        );
        assert!(
            after
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER))),
            "a detectable summary message must still be present"
        );
    }

    #[tokio::test]
    async fn disabled_compaction_surfaces_overflow_error() {
        use aisdk::core::messages::{Message, SystemMessage, UserMessage};
        let mut q = std::collections::VecDeque::new();
        q.push_back(Err(overflow_err()));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        session_manager
            .add_message(&sid, Message::System(SystemMessage::new("sys")))
            .await
            .unwrap();
        session_manager.add_message(&sid, Message::User(UserMessage::new("u1"))).await.unwrap();

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: false,
                keep_recent_messages: 8,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let res = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await;
        assert!(res.is_err(), "disabled compaction must surface the overflow error");
    }

    /// Helper: builds a `ServerState` around `provider` with the given
    /// `compaction` policy and `context_window`, and a session pre-seeded
    /// with `last_context_tokens` (simulating "as of the prior turn").
    async fn state_with_context_usage(
        provider: QueueProvider,
        compaction: CompactionConfig,
        context_window: u64,
        last_context_tokens: u64,
    ) -> (ServerState, DriftSessionId) {
        use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id.clone();
        for m in [
            Message::System(SystemMessage::new("sys")),
            Message::User(UserMessage::new("u1")),
            Message::Assistant(AssistantMessage::from("a1".to_string())),
            Message::User(UserMessage::new("u2")),
            Message::Assistant(AssistantMessage::from("a2".to_string())),
            Message::User(UserMessage::new("u3")),
        ] {
            session_manager.add_message(&sid, m).await.unwrap();
        }
        session_manager.add_token_usage(&sid, last_context_tokens, 0, 0, 0).await;

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction,
            context_window,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        (state, sid)
    }

    #[tokio::test]
    async fn proactive_compaction_triggers_above_threshold() {
        use drift_core::compaction::COMPACTION_MARKER;

        // Queue: proactive compact_once's summarization call, then the turn's
        // provider call (which runs after the pre-check has already compacted).
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(ok_text("SUMMARY OF EARLIER MESSAGES")));
        q.push_back(Ok(ok_text("final answer")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let compaction = CompactionConfig {
            enabled: true,
            keep_recent_messages: 1,
            max_rounds: 2,
            auto_compact: true,
            auto_compact_threshold: 0.9,
            auto_compact_warn_threshold: 0.7,
            summary_style: crate::config::SummaryStyle::Prose,
        };
        // context_window=100, last_context_tokens=95 -> ratio 0.95 >= 0.9.
        let (state, sid) = state_with_context_usage(provider, compaction, 100, 95).await;
        let session_manager = state.session_manager.clone();

        let out =
            AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
        assert_eq!(out, "final answer");

        let after = session_manager.get_messages(&sid).await.unwrap();
        assert!(
            after
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER))),
            "proactive compaction must have run and left a detectable summary"
        );
    }

    #[tokio::test]
    async fn proactive_compaction_below_threshold_does_not_mutate_history() {
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(ok_text("final answer")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let compaction = CompactionConfig {
            enabled: true,
            keep_recent_messages: 1,
            max_rounds: 2,
            auto_compact: true,
            auto_compact_threshold: 0.9,
            auto_compact_warn_threshold: 0.7,
            summary_style: crate::config::SummaryStyle::Prose,
        };
        // ratio 0.5 -- below both thresholds.
        let (state, sid) = state_with_context_usage(provider, compaction, 100, 50).await;
        let session_manager = state.session_manager.clone();

        let before = session_manager.get_messages(&sid).await.unwrap().len();
        let out =
            AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
        assert_eq!(out, "final answer");

        let after_count = session_manager.get_messages(&sid).await.unwrap();
        // history grows by exactly the new user+assistant turn message(s);
        // no summary marker should appear.
        assert!(
            !after_count
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content.starts_with(drift_core::compaction::COMPACTION_MARKER))),
            "no proactive compaction should occur below the warn threshold"
        );
        assert!(before <= after_count.len());
    }

    #[tokio::test]
    async fn proactive_compaction_disabled_via_auto_compact_flag() {
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(ok_text("final answer")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let compaction = CompactionConfig {
            enabled: true,
            keep_recent_messages: 1,
            max_rounds: 2,
            auto_compact: false, // disabled
            auto_compact_threshold: 0.9,
            auto_compact_warn_threshold: 0.7,
            summary_style: crate::config::SummaryStyle::Prose,
        };
        // ratio 0.99 -- would trigger if auto_compact were enabled.
        let (state, sid) = state_with_context_usage(provider, compaction, 100, 99).await;
        let session_manager = state.session_manager.clone();

        AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();

        let after = session_manager.get_messages(&sid).await.unwrap();
        assert!(
            !after
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content.starts_with(drift_core::compaction::COMPACTION_MARKER))),
            "auto_compact: false must disable the proactive check"
        );
    }

    #[tokio::test]
    async fn context_warning_notice_emitted_in_warn_band() {
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(ok_text("final answer")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let compaction = CompactionConfig {
            enabled: true,
            keep_recent_messages: 1,
            max_rounds: 2,
            auto_compact: true,
            auto_compact_threshold: 0.9,
            auto_compact_warn_threshold: 0.7,
            summary_style: crate::config::SummaryStyle::Prose,
        };
        // ratio 0.8 -- inside the warn band, below the compact threshold.
        let (state, sid) = state_with_context_usage(provider, compaction, 100, 80).await;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
        AcpServer::run_tool_calling_loop(state, &sid, None, Some(tx), None, None).await.unwrap();

        let texts = drain_thought_texts(&mut rx);
        assert!(
            texts.iter().any(|t| t.contains("context usage")),
            "expected an advisory context-usage notice, got: {texts:?}"
        );
    }

    #[test]
    fn structured_summary_prompt_contains_fixed_sections() {
        use aisdk::core::messages::{Message, UserMessage};
        let msgs = vec![Message::User(UserMessage::new("hi"))];
        let prompt =
            AcpServer::build_summary_prompt(&msgs, crate::config::SummaryStyle::Structured);
        let system_text = prompt
            .iter()
            .find_map(|m| match m {
                Message::System(s) => Some(s.content.clone()),
                _ => None,
            })
            .expect("structured prompt must include a system instruction");
        assert!(system_text.contains("Primary Request and Intent"));
        assert!(system_text.contains("Pending Tasks"));
        assert!(system_text.contains("Current Work and Next Step"));
    }

    #[test]
    fn prose_summary_prompt_omits_structured_sections() {
        use aisdk::core::messages::{Message, UserMessage};
        let msgs = vec![Message::User(UserMessage::new("hi"))];
        let prompt = AcpServer::build_summary_prompt(&msgs, crate::config::SummaryStyle::Prose);
        let system_text = prompt
            .iter()
            .find_map(|m| match m {
                Message::System(s) => Some(s.content.clone()),
                _ => None,
            })
            .expect("prose prompt must include a system instruction");
        assert!(!system_text.contains("Primary Request and Intent"));
        assert!(system_text.contains("plain prose"));
    }

    #[test]
    fn test_assistant_tool_call_messages_preserve_id_and_name() {
        // Strict providers reject a tool_result whose id has no matching
        // assistant tool_use. The persisted assistant turn must therefore carry
        // a ToolCall block with the originating id/name, not just the text.
        let calls = vec![ToolCall {
            name: "get_weather".to_string(),
            arguments: serde_json::json!({ "city": "NYC" }),
            id: Some("call-abc".to_string()),
        }];
        let messages =
            AcpServer::create_assistant_tool_call_messages("Let me check.", &calls, None, false);

        // One text message + one tool-call message.
        assert_eq!(messages.len(), 2);
        let tool_call = messages
            .iter()
            .find_map(|m| match m {
                Message::Assistant(a) => match &a.content {
                    LanguageModelResponseContentType::ToolCall(info) => Some(info),
                    _ => None,
                },
                _ => None,
            })
            .expect("expected an assistant ToolCall message");
        assert_eq!(tool_call.tool.id, "call-abc");
        assert_eq!(tool_call.tool.name, "get_weather");
    }

    #[test]
    fn test_assistant_tool_call_messages_skip_empty_text() {
        let calls = vec![ToolCall {
            name: "do_thing".to_string(),
            arguments: serde_json::json!({}),
            id: Some("call-1".to_string()),
        }];
        let messages = AcpServer::create_assistant_tool_call_messages("", &calls, None, false);
        // Empty text must not produce a stray empty assistant text message.
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn test_parallel_tool_calls_collapse_into_one_message() {
        // Parallel calls persisted as consecutive single-call assistant
        // messages replay fine against Anthropic-shaped APIs but are rejected
        // by OpenAI-shaped ones (DeepSeek: "An assistant message with
        // 'tool_calls' must be followed by tool messages responding to each
        // 'tool_call_id'"), breaking provider switching. They must collapse
        // into ONE multi-call message.
        let calls = vec![
            ToolCall {
                name: "file_read".to_string(),
                arguments: serde_json::json!({ "path": "a.rs" }),
                id: Some("call-a".to_string()),
            },
            ToolCall {
                name: "directory_list".to_string(),
                arguments: serde_json::json!({ "path": "." }),
                id: Some("call-b".to_string()),
            },
        ];
        let messages = AcpServer::create_assistant_tool_call_messages("", &calls, None, false);
        assert_eq!(messages.len(), 1, "parallel calls must be one message");
        match &messages[0] {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::ReasonedResponse {
                    reasoning,
                    text,
                    tool_calls,
                    ..
                } => {
                    assert!(reasoning.is_empty());
                    assert!(text.is_empty());
                    assert_eq!(tool_calls.len(), 2);
                    assert_eq!(tool_calls[0].tool.id, "call-a");
                    assert_eq!(tool_calls[1].tool.id, "call-b");
                }
                other => panic!("expected ReasonedResponse, got {other:?}"),
            },
            _ => panic!("expected an assistant message"),
        }
    }

    #[test]
    fn test_parallel_tool_calls_with_text_still_one_message() {
        let calls = vec![
            ToolCall {
                name: "a".to_string(),
                arguments: serde_json::json!({}),
                id: Some("c1".to_string()),
            },
            ToolCall {
                name: "b".to_string(),
                arguments: serde_json::json!({}),
                id: Some("c2".to_string()),
            },
        ];
        let messages =
            AcpServer::create_assistant_tool_call_messages("checking both", &calls, None, false);
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::ReasonedResponse { text, tool_calls, .. } => {
                    assert_eq!(text, "checking both");
                    assert_eq!(tool_calls.len(), 2);
                }
                other => panic!("expected ReasonedResponse, got {other:?}"),
            },
            _ => panic!("expected an assistant message"),
        }
    }

    #[test]
    fn test_assistant_tool_call_messages_preserve_reasoning() {
        // Thinking models (DeepSeek) require reasoning_content to be replayed
        // with the tool call, collapsed into one ReasonedResponse message.
        let calls = vec![ToolCall {
            name: "file_glob".to_string(),
            arguments: serde_json::json!({ "pattern": "**/*jvm*" }),
            id: Some("call-r1".to_string()),
        }];
        let messages = AcpServer::create_assistant_tool_call_messages(
            "Let me search.",
            &calls,
            Some("The user wants jvm files, so I will glob."),
            false,
        );

        // Reasoning collapses text + tool calls into a single assistant message.
        assert_eq!(messages.len(), 1);
        match &messages[0] {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::ReasonedResponse {
                    reasoning,
                    text,
                    tool_calls,
                    ..
                } => {
                    assert_eq!(reasoning, "The user wants jvm files, so I will glob.");
                    assert_eq!(text, "Let me search.");
                    assert_eq!(tool_calls.len(), 1);
                    assert_eq!(tool_calls[0].tool.id, "call-r1");
                    assert_eq!(tool_calls[0].tool.name, "file_glob");
                }
                other => panic!("expected ReasonedResponse, got {other:?}"),
            },
            _ => panic!("expected an assistant message"),
        }
    }

    #[test]
    fn requires_reasoning_content_forces_reasoned_response_even_without_reasoning() {
        // DeepSeek's thinking mode rejects a replayed assistant message that
        // omits `reasoning_content` entirely, even on a turn that produced
        // none. When `requires_reasoning_content` is set, a single call with
        // no reasoning must still collapse into a `ReasonedResponse` (which
        // always serializes the field, empty or not) rather than the plain
        // `ToolCall` shape.
        let calls = vec![ToolCall {
            name: "get_weather".to_string(),
            arguments: serde_json::json!({ "city": "NYC" }),
            id: Some("call-dr1".to_string()),
        }];
        let messages = AcpServer::create_assistant_tool_call_messages("", &calls, None, true);

        assert_eq!(messages.len(), 1, "must collapse into one ReasonedResponse message");
        match &messages[0] {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::ReasonedResponse {
                    reasoning,
                    tool_calls,
                    ..
                } => {
                    assert_eq!(reasoning, "", "reasoning field must be present (empty)");
                    assert_eq!(tool_calls.len(), 1);
                    assert_eq!(tool_calls[0].tool.id, "call-dr1");
                }
                other => panic!("expected ReasonedResponse, got {other:?}"),
            },
            _ => panic!("expected an assistant message"),
        }
    }

    #[test]
    fn requires_reasoning_content_false_keeps_the_simple_shape() {
        // Sanity check that the flag is opt-in: providers that don't require
        // the field keep the existing lean ToolCall-only shape.
        let calls = vec![ToolCall {
            name: "get_weather".to_string(),
            arguments: serde_json::json!({ "city": "NYC" }),
            id: Some("call-dr2".to_string()),
        }];
        let messages = AcpServer::create_assistant_tool_call_messages("", &calls, None, false);

        assert_eq!(messages.len(), 1);
        match &messages[0] {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::ToolCall(info) => {
                    assert_eq!(info.tool.id, "call-dr2");
                }
                other => panic!("expected plain ToolCall, got {other:?}"),
            },
            _ => panic!("expected an assistant message"),
        }
    }

    // Coverage for "does 'deepseek' default to requiring reasoning_content"
    // now lives in drift-provider's
    // `default_requires_reasoning_content_is_true_only_for_deepseek_variants`
    // and `effective_requires_reasoning_content_*` tests, next to
    // `DriftProviderConfig` itself.

    #[tokio::test]
    async fn test_session_manager_add_and_get_messages() {
        let manager = make_session_manager();
        let session = manager.create_session_with_id("test-session", "Test".to_string()).await;

        manager.add_message(&session.id, Message::User("Hello".into())).await.unwrap();

        let messages = manager.get_messages(&session.id).await.unwrap();
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn test_acp_server_list_tools_empty() {
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let registry = ToolRegistry::new();
        let mcp_manager = McpClientManager::new();
        let session_manager = make_session_manager();

        let server = AcpServer::new(
            config,
            registry,
            mcp_manager,
            session_manager,
            None,
            None,
            false,
            CompactionConfig::default(),
            PermissionRuntime::default(),
            String::new(),
            None,
            MemoryBinding::empty(),
            crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            Default::default(),
            Duration::from_secs(30),
            std::sync::Arc::new(crate::config::DriftConfig::default()),
        )
        .unwrap();
        assert!(server.list_tools().is_empty());
    }

    #[test]
    fn test_acp_server_list_tools_with_tools() {
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let mcp_manager = McpClientManager::new();
        let session_manager = make_session_manager();

        let server = AcpServer::new(
            config,
            registry,
            mcp_manager,
            session_manager,
            None,
            None,
            false,
            CompactionConfig::default(),
            PermissionRuntime::default(),
            String::new(),
            None,
            MemoryBinding::empty(),
            crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            Default::default(),
            Duration::from_secs(30),
            std::sync::Arc::new(crate::config::DriftConfig::default()),
        )
        .unwrap();
        let tools = server.list_tools();
        assert_eq!(tools.len(), 1);
        assert!(tools.contains(&"mock_tool".to_string()));
    }

    #[test]
    fn test_acp_server_state_access() {
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let registry = ToolRegistry::new();
        let mcp_manager = McpClientManager::new();
        let session_manager = make_session_manager();

        let server = AcpServer::new(
            config,
            registry,
            mcp_manager,
            session_manager,
            None,
            None,
            false,
            CompactionConfig::default(),
            PermissionRuntime::default(),
            String::new(),
            None,
            MemoryBinding::empty(),
            crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            Default::default(),
            Duration::from_secs(30),
            std::sync::Arc::new(crate::config::DriftConfig::default()),
        )
        .unwrap();
        let state = server.state();
        assert!(state.tool_registry.list().is_empty());
    }

    #[test]
    fn test_acp_server_error_display() {
        let error = AcpServerError::SessionNotFound("test".to_string());
        assert!(error.to_string().contains("test"));
    }

    #[test]
    fn test_acp_server_error_invalid_request() {
        let error = AcpServerError::InvalidRequest("bad request".to_string());
        assert!(error.to_string().contains("bad request"));
    }

    #[test]
    fn test_tool_error_display() {
        let error = AcpServerError::ToolError("execution failed".to_string());
        assert!(error.to_string().contains("execution failed"));
    }

    #[test]
    fn test_message_builder_creates_messages() {
        let messages = Message::builder()
            .system("You are helpful")
            .user("Hello")
            .assistant("Hi there")
            .build();

        assert_eq!(messages.len(), 3);
    }

    #[test]
    fn test_message_build_single() {
        let message = Message::User("Test".into());
        match message {
            Message::User(_) => {}
            _ => panic!("Expected User message"),
        }
    }

    #[test]
    fn test_extract_text_from_prompt_empty() {
        let blocks = Vec::new();
        let text = extract_text_from_prompt(&blocks);
        assert!(text.is_empty());
    }

    #[test]
    fn test_extract_text_from_prompt_with_text() {
        let blocks = vec![
            create_text_content_block("Hello".to_string()),
            create_text_content_block("World".to_string()),
        ];
        let text = extract_text_from_prompt(&blocks);
        assert_eq!(text, "Hello\nWorld");
    }

    #[test]
    fn test_create_text_content_block() {
        let block = create_text_content_block("test".to_string());
        match block {
            ContentBlock::Text(text_content) => {
                assert_eq!(text_content.text, "test");
            }
            _ => panic!("Expected Text content block"),
        }
    }

    #[test]
    fn test_extract_media_from_prompt_empty_for_text_only_blocks() {
        let blocks = vec![create_text_content_block("just text".to_string())];
        let media = extract_media_from_prompt(&blocks);
        assert!(media.is_empty());
    }

    #[test]
    fn test_extract_media_from_prompt_collects_image_blocks() {
        use agent_client_protocol::schema::v1::ImageContent;
        let blocks = vec![
            create_text_content_block("what is this?".to_string()),
            ContentBlock::Image(ImageContent::new("aGVsbG8=", "image/png")),
        ];
        let media = extract_media_from_prompt(&blocks);
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].data, "aGVsbG8=");
        assert_eq!(media[0].mime_type, "image/png");
    }

    #[test]
    fn test_extract_media_from_prompt_collects_multiple_images_in_order() {
        use agent_client_protocol::schema::v1::ImageContent;
        let blocks = vec![
            ContentBlock::Image(ImageContent::new("aW1hZ2Ux", "image/png")),
            ContentBlock::Image(ImageContent::new("aW1hZ2Uy", "image/jpeg")),
        ];
        let media = extract_media_from_prompt(&blocks);
        assert_eq!(media.len(), 2);
        assert_eq!(media[0].mime_type, "image/png");
        assert_eq!(media[1].mime_type, "image/jpeg");
    }

    #[test]
    fn test_extract_media_from_prompt_collects_audio_blocks() {
        use agent_client_protocol::schema::v1::AudioContent;
        let blocks = vec![ContentBlock::Audio(AudioContent::new("YXVkaW8=", "audio/wav"))];
        let media = extract_media_from_prompt(&blocks);
        assert_eq!(media.len(), 1);
        assert_eq!(media[0].data, "YXVkaW8=");
        assert_eq!(media[0].mime_type, "audio/wav");
    }

    // ========================================================================
    // Tool Calling Tests
    // ========================================================================

    #[tokio::test]
    async fn test_execute_tool_calls_empty() {
        let registry = Arc::new(ToolRegistry::new());
        let tool_calls: Vec<drift_provider::ToolCall> = Vec::new();

        let results =
            AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test())
                .await;
        assert!(results.is_empty());
    }

    #[tokio::test]
    async fn test_execute_tool_calls_with_tools() {
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let registry = Arc::new(registry);

        let tool_calls = vec![drift_provider::ToolCall {
            name: "mock_tool".to_string(),
            arguments: serde_json::json!({ "test": "value" }),
            id: Some("call-1".to_string()),
        }];

        let results =
            AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test())
                .await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "mock_tool");
        assert!(!results[0].is_error);
        assert_eq!(results[0].id, Some("call-1".to_string()));
    }

    #[tokio::test]
    async fn test_execute_tool_calls_tool_not_found() {
        let registry = Arc::new(ToolRegistry::new());

        let tool_calls = vec![drift_provider::ToolCall {
            name: "nonexistent_tool".to_string(),
            arguments: serde_json::json!({}),
            id: None,
        }];

        let results =
            AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test())
                .await;
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "nonexistent_tool");
        assert!(results[0].is_error);
        assert!(results[0].content["error"].is_string());
    }

    #[tokio::test]
    async fn test_execute_tool_calls_multiple_tools() {
        struct EchoTool;
        impl DriftTool for EchoTool {
            fn name(&self) -> &str {
                "echo_tool"
            }
            fn description(&self) -> &str {
                "Echoes input"
            }
            fn execute(
                &self,
                input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                Ok(input.clone())
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        registry.register("echo_tool", EchoTool);
        let registry = Arc::new(registry);

        let tool_calls = vec![
            drift_provider::ToolCall {
                name: "mock_tool".to_string(),
                arguments: serde_json::json!({ "first": true }),
                id: Some("call-1".to_string()),
            },
            drift_provider::ToolCall {
                name: "echo_tool".to_string(),
                arguments: serde_json::json!({ "second": true }),
                id: Some("call-2".to_string()),
            },
        ];

        let results =
            AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test())
                .await;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].name, "mock_tool");
        assert_eq!(results[1].name, "echo_tool");
        assert!(!results[0].is_error);
        assert!(!results[1].is_error);
    }

    // ========================================================================
    // Tool Message Conversion Tests
    // ========================================================================

    #[test]
    fn test_create_tool_message_success() {
        let tool_result = ToolResult {
            name: "file_read".to_string(),
            content: serde_json::json!({ "content": "hello world" }),
            is_error: false,
            id: Some("call-123".to_string()),
        };

        let message = AcpServer::create_tool_message(&tool_result);

        match message {
            Message::Tool(info) => {
                assert_eq!(info.tool.name, "file_read");
                assert_eq!(info.tool.id, "call-123");
                assert!(info.output.is_ok());
            }
            _ => panic!("Expected Tool message"),
        }
    }

    #[test]
    fn test_create_tool_message_error() {
        let tool_result = ToolResult {
            name: "file_read".to_string(),
            content: serde_json::json!({ "error": "file not found" }),
            is_error: true,
            id: Some("call-456".to_string()),
        };

        let message = AcpServer::create_tool_message(&tool_result);

        match message {
            Message::Tool(info) => {
                assert_eq!(info.tool.name, "file_read");
                assert!(info.output.is_ok());
                let output = info.output.unwrap();
                assert!(output["error"].is_object());
            }
            _ => panic!("Expected Tool message"),
        }
    }

    #[test]
    fn test_create_tool_message_without_id() {
        let tool_result = ToolResult {
            name: "shell_exec".to_string(),
            content: serde_json::json!({ "output": "test" }),
            is_error: false,
            id: None,
        };

        let message = AcpServer::create_tool_message(&tool_result);

        match message {
            Message::Tool(info) => {
                assert_eq!(info.tool.name, "shell_exec");
                assert!(info.tool.id.is_empty());
            }
            _ => panic!("Expected Tool message"),
        }
    }

    /// A real, decodable 1x1 PNG's base64, base64-encoded again via
    /// `media_read`'s own encoding step -- used wherever a test needs
    /// `extract_tool_media`'s decode-and-validate step to actually accept
    /// the entry (unlike a placeholder like `"hello"`'s base64, which isn't
    /// valid image bytes and would now be dropped as undecodable).
    const TEST_TINY_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQottAAAAABJRU5ErkJggg==";

    #[test]
    fn test_create_tool_message_lifts_media_field_and_strips_it_from_output() {
        let tool_result = ToolResult {
            name: "media_read".to_string(),
            content: serde_json::json!({
                "path": "photo.png",
                "mime_type": "image/png",
                "bytes": 67,
                "media": [{ "data": TEST_TINY_PNG_BASE64, "mime_type": "image/png" }],
            }),
            is_error: false,
            id: Some("call-media".to_string()),
        };

        let message = AcpServer::create_tool_message(&tool_result);

        match message {
            Message::Tool(info) => {
                assert_eq!(info.media.len(), 1, "media must be lifted onto ToolResultInfo::media");
                assert_eq!(info.media[0].data, TEST_TINY_PNG_BASE64);
                assert_eq!(info.media[0].mime_type, "image/png");

                let output = info.output.expect("successful result");
                assert!(
                    output.get("media").is_none(),
                    "media must be stripped from output once lifted: {output}"
                );
                assert_eq!(output["path"], "photo.png", "other output fields survive: {output}");
            }
            _ => panic!("Expected Tool message"),
        }
    }

    #[test]
    fn test_create_tool_message_drops_media_that_does_not_decode_as_an_image() {
        // A tool (bug, misbehaving MCP tool, script) claiming image/png for
        // bytes that aren't actually a decodable image must have that entry
        // dropped, not forwarded to the provider as bogus image data.
        let tool_result = ToolResult {
            name: "buggy_tool".to_string(),
            content: serde_json::json!({
                "note": "oops",
                "media": [{ "data": "bm90IGFuIGltYWdl", "mime_type": "image/png" }],
            }),
            is_error: false,
            id: Some("call-bad-media".to_string()),
        };

        let message = AcpServer::create_tool_message(&tool_result);

        match message {
            Message::Tool(info) => {
                assert!(info.media.is_empty(), "undecodable media must not be lifted");
                let output = info.output.expect("successful result");
                assert_eq!(
                    output["media"][0]["mime_type"], "image/png",
                    "the malformed media field is preserved verbatim in output: {output}"
                );
            }
            _ => panic!("Expected Tool message"),
        }
    }

    #[test]
    fn test_create_tool_message_without_media_field_is_unaffected() {
        let tool_result = ToolResult {
            name: "file_read".to_string(),
            content: serde_json::json!({ "content": "hello world" }),
            is_error: false,
            id: Some("call-123".to_string()),
        };

        let message = AcpServer::create_tool_message(&tool_result);

        match message {
            Message::Tool(info) => {
                assert!(info.media.is_empty());
                assert_eq!(info.output.unwrap(), serde_json::json!({ "content": "hello world" }));
            }
            _ => panic!("Expected Tool message"),
        }
    }

    #[test]
    fn test_create_tool_message_malformed_media_field_is_left_untouched() {
        let tool_result = ToolResult {
            name: "weird_tool".to_string(),
            content: serde_json::json!({ "media": "not-an-array" }),
            is_error: false,
            id: Some("call-789".to_string()),
        };

        let message = AcpServer::create_tool_message(&tool_result);

        match message {
            Message::Tool(info) => {
                assert!(info.media.is_empty(), "malformed media must not be lifted");
                assert_eq!(
                    info.output.unwrap(),
                    serde_json::json!({ "media": "not-an-array" }),
                    "malformed media field must be preserved verbatim in output"
                );
            }
            _ => panic!("Expected Tool message"),
        }
    }

    // ========================================================================
    // Parallel Tool Execution Tests
    // ========================================================================

    #[tokio::test]
    async fn test_execute_tool_calls_parallel_execution() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        struct SlowTool {
            counter: Arc<AtomicUsize>,
            sleep_ms: u64,
        }

        impl DriftTool for SlowTool {
            fn name(&self) -> &str {
                "slow_tool"
            }

            fn description(&self) -> &str {
                "A slow tool for testing parallel execution"
            }

            fn execute(
                &self,
                input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                self.counter.fetch_add(1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(self.sleep_ms));
                Ok(serde_json::json!({
                    "input": input,
                    "count": self.counter.load(Ordering::SeqCst)
                }))
            }
        }

        let counter = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register("slow_tool", SlowTool { counter: counter.clone(), sleep_ms: 100 });
        let registry = Arc::new(registry);

        let tool_calls = vec![
            ToolCall {
                name: "slow_tool".to_string(),
                arguments: serde_json::json!({ "id": 1 }),
                id: Some("call-1".to_string()),
            },
            ToolCall {
                name: "slow_tool".to_string(),
                arguments: serde_json::json!({ "id": 2 }),
                id: Some("call-2".to_string()),
            },
            ToolCall {
                name: "slow_tool".to_string(),
                arguments: serde_json::json!({ "id": 3 }),
                id: Some("call-3".to_string()),
            },
        ];

        let start = std::time::Instant::now();
        let results =
            AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test())
                .await;
        let elapsed = start.elapsed();

        assert_eq!(results.len(), 3);
        assert_eq!(counter.load(Ordering::SeqCst), 3);

        assert!(
            elapsed < Duration::from_millis(280),
            "Parallel execution should take less than serial time (took {:?})",
            elapsed
        );
    }

    #[tokio::test]
    async fn test_execute_tool_calls_order_preserved() {
        struct IndexedTool;

        impl DriftTool for IndexedTool {
            fn name(&self) -> &str {
                "indexed_tool"
            }

            fn description(&self) -> &str {
                "Returns the index from arguments"
            }

            fn execute(
                &self,
                input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                let index = input["index"].as_i64().unwrap_or(0);
                let sleep_ms = (3 - index) * 50;
                std::thread::sleep(std::time::Duration::from_millis(sleep_ms as u64));
                Ok(serde_json::json!({ "index": index }))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("indexed_tool", IndexedTool);
        let registry = Arc::new(registry);

        let tool_calls = vec![
            ToolCall {
                name: "indexed_tool".to_string(),
                arguments: serde_json::json!({ "index": 0 }),
                id: Some("call-0".to_string()),
            },
            ToolCall {
                name: "indexed_tool".to_string(),
                arguments: serde_json::json!({ "index": 1 }),
                id: Some("call-1".to_string()),
            },
            ToolCall {
                name: "indexed_tool".to_string(),
                arguments: serde_json::json!({ "index": 2 }),
                id: Some("call-2".to_string()),
            },
        ];

        let results =
            AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test())
                .await;

        assert_eq!(results.len(), 3);
        for (i, result) in results.iter().enumerate() {
            assert_eq!(result.id, Some(format!("call-{}", i)));
            assert!(!result.is_error);
            assert_eq!(result.content["index"].as_i64().unwrap(), i as i64);
        }
    }

    #[tokio::test]
    async fn test_execute_tool_calls_partial_failure() {
        struct FailingTool {
            should_fail: bool,
        }

        impl DriftTool for FailingTool {
            fn name(&self) -> &str {
                "failing_tool"
            }

            fn description(&self) -> &str {
                "May fail depending on configuration"
            }

            fn execute(
                &self,
                input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                if self.should_fail {
                    Err("Intentional failure".into())
                } else {
                    Ok(serde_json::json!({ "success": true, "input": input }))
                }
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("good_tool", FailingTool { should_fail: false });
        registry.register("bad_tool", FailingTool { should_fail: true });
        let registry = Arc::new(registry);

        let tool_calls = vec![
            ToolCall {
                name: "good_tool".to_string(),
                arguments: serde_json::json!({ "id": 1 }),
                id: Some("call-1".to_string()),
            },
            ToolCall {
                name: "bad_tool".to_string(),
                arguments: serde_json::json!({ "id": 2 }),
                id: Some("call-2".to_string()),
            },
            ToolCall {
                name: "good_tool".to_string(),
                arguments: serde_json::json!({ "id": 3 }),
                id: Some("call-3".to_string()),
            },
            ToolCall {
                name: "nonexistent".to_string(),
                arguments: serde_json::json!({}),
                id: Some("call-4".to_string()),
            },
        ];

        let results =
            AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test())
                .await;

        assert_eq!(results.len(), 4);

        assert_eq!(results[0].name, "good_tool");
        assert!(!results[0].is_error);
        assert_eq!(results[0].id, Some("call-1".to_string()));

        assert_eq!(results[1].name, "bad_tool");
        assert!(results[1].is_error);
        assert_eq!(results[1].id, Some("call-2".to_string()));

        assert_eq!(results[2].name, "good_tool");
        assert!(!results[2].is_error);
        assert_eq!(results[2].id, Some("call-3".to_string()));

        assert_eq!(results[3].name, "nonexistent");
        assert!(results[3].is_error);
        assert_eq!(results[3].id, Some("call-4".to_string()));
    }

    #[tokio::test]
    async fn test_execute_tool_calls_with_panic() {
        struct PanicTool;

        impl DriftTool for PanicTool {
            fn name(&self) -> &str {
                "panic_tool"
            }

            fn description(&self) -> &str {
                "Panics when executed"
            }

            fn execute(
                &self,
                _input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                panic!("Intentional panic for testing");
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("safe_tool", MockTool);
        registry.register("panic_tool", PanicTool);
        let registry = Arc::new(registry);

        let tool_calls = vec![
            ToolCall {
                name: "safe_tool".to_string(),
                arguments: serde_json::json!({ "id": 1 }),
                id: Some("call-1".to_string()),
            },
            ToolCall {
                name: "panic_tool".to_string(),
                arguments: serde_json::json!({}),
                id: Some("call-2".to_string()),
            },
            ToolCall {
                name: "safe_tool".to_string(),
                arguments: serde_json::json!({ "id": 3 }),
                id: Some("call-3".to_string()),
            },
        ];

        let results =
            AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test())
                .await;

        assert_eq!(results.len(), 3);

        assert_eq!(results[0].name, "safe_tool");
        assert!(!results[0].is_error);
        assert_eq!(results[0].id, Some("call-1".to_string()));

        assert_eq!(results[1].name, "panic_tool");
        assert!(results[1].is_error);
        assert!(results[1].content["error"].as_str().unwrap().contains("panicked"));
        assert_eq!(results[1].id, Some("call-2".to_string()));

        assert_eq!(results[2].name, "safe_tool");
        assert!(!results[2].is_error);
        assert_eq!(results[2].id, Some("call-3".to_string()));
    }

    #[tokio::test]
    async fn test_execute_tool_calls_join_error_preserves_identity_fallback() {
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let registry = Arc::new(registry);

        let tool_calls = vec![
            ToolCall {
                name: "mock_tool".to_string(),
                arguments: serde_json::json!({ "id": 1 }),
                id: Some("call-1".to_string()),
            },
            ToolCall {
                name: "mock_tool".to_string(),
                arguments: serde_json::json!({ "id": 2 }),
                id: Some("call-2".to_string()),
            },
        ];

        let results =
            AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test())
                .await;

        assert_eq!(results.len(), 2);
        for (i, result) in results.iter().enumerate() {
            assert_eq!(result.name, "mock_tool");
            assert_eq!(result.id, Some(format!("call-{}", i + 1)));
            assert!(!result.is_error);
        }
    }

    #[tokio::test]
    async fn test_execute_tool_calls_timeout_preserves_tool_identity() {
        use std::sync::atomic::{AtomicBool, Ordering};

        struct HangingTool {
            started: Arc<AtomicBool>,
        }

        impl DriftTool for HangingTool {
            fn name(&self) -> &str {
                "hanging_tool"
            }

            fn description(&self) -> &str {
                "Hangs to test timeout scenarios"
            }

            fn execute(
                &self,
                _input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                self.started.store(true, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_secs(5));
                Ok(serde_json::json!({ "done": true }))
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new();
        registry.register("hanging_tool", HangingTool { started: started.clone() });
        let registry = Arc::new(registry);

        let tool_calls = vec![ToolCall {
            name: "hanging_tool".to_string(),
            arguments: serde_json::json!({}),
            id: Some("call-timeout-1".to_string()),
        }];

        let results =
            AcpServer::execute_tool_calls(&registry, &tool_calls, None, SessionContext::test())
                .await;

        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "hanging_tool");
        assert_eq!(results[0].id, Some("call-timeout-1".to_string()));
        assert!(results[0].is_error);
        assert!(results[0].content["error"].as_str().unwrap().contains("timed out"));
    }

    #[test]
    fn effective_tool_timeout_uses_default_when_call_requests_none() {
        let timeout = AcpServer::effective_tool_timeout(
            Duration::from_secs(30),
            &serde_json::json!({ "command": "echo hi" }),
        );
        assert_eq!(timeout, Duration::from_secs(30));
    }

    #[test]
    fn effective_tool_timeout_extends_past_the_default_when_the_call_requests_longer() {
        // A call requesting more than the outer default (e.g. shell_exec's
        // own timeout_secs, default 120s) must not be truncated by the
        // outer wrapper's shorter default.
        let timeout = AcpServer::effective_tool_timeout(
            Duration::from_secs(30),
            &serde_json::json!({ "command": "sleep 60", "timeout_secs": 120 }),
        );
        assert_eq!(timeout, Duration::from_secs(120));
    }

    #[test]
    fn effective_tool_timeout_honors_a_shorter_request_than_the_default() {
        // A call explicitly requesting a *shorter* timeout than the outer
        // default must get exactly that shorter timeout, not have it
        // silently overridden back up to the default -- an explicit
        // per-call timeout_secs always takes priority over the default,
        // whether it asks for more time or less.
        let timeout = AcpServer::effective_tool_timeout(
            Duration::from_secs(30),
            &serde_json::json!({ "command": "echo hi", "timeout_secs": 5 }),
        );
        assert_eq!(timeout, Duration::from_secs(5));
    }

    #[test]
    fn effective_tool_timeout_ignores_a_non_numeric_timeout_secs() {
        let timeout = AcpServer::effective_tool_timeout(
            Duration::from_secs(30),
            &serde_json::json!({ "timeout_secs": "not-a-number" }),
        );
        assert_eq!(timeout, Duration::from_secs(30));
    }

    #[tokio::test]
    async fn a_tool_s_own_longer_timeout_secs_is_not_truncated_by_the_outer_default() {
        // Regression test for the outer per-call wrapper silently truncating
        // a tool's own longer, explicitly-requested timeout: a call whose
        // own `timeout_secs` asks for more time than the outer default must
        // actually get that much time, not be killed at the shorter default.
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SlowTool {
            started: Arc<AtomicBool>,
        }

        impl DriftTool for SlowTool {
            fn name(&self) -> &str {
                "slow_tool"
            }

            fn description(&self) -> &str {
                "Sleeps longer than the outer default timeout but within its own timeout_secs"
            }

            fn execute(
                &self,
                _input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                self.started.store(true, Ordering::SeqCst);
                // Longer than the 1s outer default used below, but within
                // the call's own requested 5s timeout_secs.
                std::thread::sleep(std::time::Duration::from_millis(1500));
                Ok(serde_json::json!({ "done": true }))
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new();
        registry.register("slow_tool", SlowTool { started: started.clone() });
        let registry = Arc::new(registry);

        let tool_calls = vec![ToolCall {
            name: "slow_tool".to_string(),
            arguments: serde_json::json!({ "timeout_secs": 5 }),
            id: Some("call-slow-1".to_string()),
        }];

        // The outer default (1s) alone would kill this call before it
        // finishes; the call's own timeout_secs (5s) must let it complete.
        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &tool_calls,
            None,
            false,
            None,
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            None,
        )
        .await;

        assert_eq!(results.len(), 1);
        assert!(started.load(Ordering::SeqCst), "the tool must have started running");
        assert!(!results[0].is_error, "the call must succeed, not time out: {:?}", results[0]);
        assert_eq!(results[0].content, serde_json::json!({ "done": true }));
    }

    /// Regression test: `execute_tool_calls_inner`'s registry-static
    /// fallback (taken when `ask` is `None`, i.e. no interactive prompter --
    /// true for both `Enforce` and `Bypass`) must consult an explicit
    /// allow-everything set when `bypass` is `true`, not fall through to
    /// the registry's own configured policy -- which reflects only the
    /// server-wide default at process startup and has no way to know a
    /// session later switched to `bypass` via `session/set_mode`.
    #[tokio::test]
    async fn bypass_flag_authorizes_a_call_the_registry_s_static_policy_would_deny() {
        struct DeniedTool;
        impl DriftTool for DeniedTool {
            fn name(&self) -> &str {
                "denied_tool"
            }
            fn description(&self) -> &str {
                "requires a permission the registry's static policy always denies"
            }
            fn required_permissions(
                &self,
                _input: &Value,
                _ctx: &SessionContext,
            ) -> Vec<drift_core::permissions::Permission> {
                vec![drift_core::permissions::Permission::ShellExec("echo hi".to_string())]
            }
            fn execute(
                &self,
                _input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                Ok(serde_json::json!({ "ran": true }))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("denied_tool", DeniedTool);
        // No allow patterns at all: the registry's own static policy denies
        // every permissioned call when consulted directly.
        registry.set_permissions(drift_core::permissions::PermissionSet::new());
        let registry = Arc::new(registry);

        let calls = vec![ToolCall {
            name: "denied_tool".to_string(),
            arguments: json!({}),
            id: Some("c1".to_string()),
        }];

        let denied = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            None,
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            None,
        )
        .await;
        assert!(
            denied[0].is_error,
            "without the bypass flag, the registry's static policy must still deny: {:?}",
            denied[0]
        );

        let allowed = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            true,
            None,
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            None,
        )
        .await;
        assert!(
            !allowed[0].is_error,
            "with the bypass flag, the call must be authorized regardless of the registry's \
             static policy: {:?}",
            allowed[0]
        );
        assert_eq!(allowed[0].content, json!({ "ran": true }));
    }

    #[tokio::test]
    async fn a_tool_s_own_shorter_timeout_secs_is_honored_not_overridden_by_the_default() {
        // Regression test for the reported bug: an agent explicitly
        // requesting a shorter timeout_secs than the outer default (e.g.
        // 15s against a 30s default) must have that shorter timeout
        // actually enforced, not silently stretched back up to the outer
        // default. Here a 1s outer default and an explicit 200ms
        // timeout_secs must kill a tool that runs for 1.5s well before the
        // outer default's own 1s would have.
        use std::sync::atomic::{AtomicBool, Ordering};

        struct SlowTool {
            started: Arc<AtomicBool>,
        }

        impl DriftTool for SlowTool {
            fn name(&self) -> &str {
                "slow_tool"
            }

            fn description(&self) -> &str {
                "Sleeps longer than its own short timeout_secs"
            }

            fn execute(
                &self,
                _input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                self.started.store(true, Ordering::SeqCst);
                std::thread::sleep(std::time::Duration::from_millis(1500));
                Ok(serde_json::json!({ "done": true }))
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let mut registry = ToolRegistry::new();
        registry.register("slow_tool", SlowTool { started: started.clone() });
        let registry = Arc::new(registry);

        let tool_calls = vec![ToolCall {
            name: "slow_tool".to_string(),
            arguments: serde_json::json!({ "timeout_secs": 1 }),
            id: Some("call-slow-2".to_string()),
        }];

        let start = std::time::Instant::now();
        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &tool_calls,
            None,
            false,
            None,
            SessionContext::test(),
            None,
            Duration::from_secs(30),
            None,
        )
        .await;
        let elapsed = start.elapsed();

        assert_eq!(results.len(), 1);
        assert!(
            results[0].is_error,
            "the call's own shorter timeout_secs must fire, not the 30s default: {:?}",
            results[0]
        );
        assert!(
            results[0].content["error"].as_str().unwrap().contains("timed out"),
            "got: {:?}",
            results[0]
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "must time out at ~1s per the call's own timeout_secs, not wait for the 30s \
             default (took {elapsed:?})"
        );
    }

    // ========================================================================
    // Tool Registry Filtering Tests
    // ========================================================================

    #[tokio::test]
    async fn test_tool_filtering_with_filter_list() {
        struct FilteredTool1;
        impl DriftTool for FilteredTool1 {
            fn name(&self) -> &str {
                "filtered_tool1"
            }
            fn description(&self) -> &str {
                "First filtered tool"
            }
            fn execute(
                &self,
                input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                Ok(serde_json::json!({ "tool": "tool1", "input": input }))
            }
        }

        struct FilteredTool2;
        impl DriftTool for FilteredTool2 {
            fn name(&self) -> &str {
                "filtered_tool2"
            }
            fn description(&self) -> &str {
                "Second filtered tool"
            }
            fn execute(
                &self,
                input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                Ok(serde_json::json!({ "tool": "tool2", "input": input }))
            }
        }

        struct ExcludedTool;
        impl DriftTool for ExcludedTool {
            fn name(&self) -> &str {
                "excluded_tool"
            }
            fn description(&self) -> &str {
                "Excluded tool"
            }
            fn execute(
                &self,
                input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                Ok(serde_json::json!({ "tool": "excluded", "input": input }))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("filtered_tool1", FilteredTool1);
        registry.register("filtered_tool2", FilteredTool2);
        registry.register("excluded_tool", ExcludedTool);
        let registry = Arc::new(registry);

        let filter: Vec<String> = vec!["filtered_tool1".to_string(), "filtered_tool2".to_string()];
        let tool_list = create_filtered_tool_list_from_registry(
            &registry,
            Some(filter.as_slice()),
            SessionContext::test(),
            false,
        );
        let tools = tool_list.tools.lock().unwrap();

        assert_eq!(tools.len(), 2);
        let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert!(tool_names.contains(&"filtered_tool1"));
        assert!(tool_names.contains(&"filtered_tool2"));
        assert!(!tool_names.contains(&"excluded_tool"));
    }

    #[tokio::test]
    async fn test_tool_filtering_no_filter_returns_all() {
        let mut registry = ToolRegistry::new();
        registry.register("tool_a", MockTool);
        let registry = Arc::new(registry);

        let tool_list = create_tool_list_from_registry(&registry, SessionContext::test(), false);
        let tools = tool_list.tools.lock().unwrap();
        assert_eq!(tools.len(), 1);
    }

    // ========================================================================
    // Evaluate Step Tests
    // ========================================================================

    #[tokio::test]
    async fn test_evaluate_goal_met() {
        let responses = vec![GenerateResponse {
            text: "YES, the goal has been met.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("eval-test-session".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("Test message".into()))
            .await
            .unwrap();

        let step = drift_core::workflow::Step {
            id: "eval_step".to_string(),
            step_type: StepType::Evaluate,
            config: serde_json::json!({}),
            transitions: vec![],
        };

        let result = AcpServer::execute_evaluate(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "YES, the goal has been met.");
        let goal_met = output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap();
        assert!(goal_met);
    }

    #[tokio::test]
    async fn test_evaluate_goal_not_met() {
        let responses = vec![GenerateResponse {
            text: "NO, goal not met yet.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("eval-test-not-met".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("Test message".into()))
            .await
            .unwrap();

        let step = drift_core::workflow::Step {
            id: "eval_step".to_string(),
            step_type: StepType::Evaluate,
            config: serde_json::json!({}),
            transitions: vec![],
        };

        let result = AcpServer::execute_evaluate(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "NO, goal not met yet.");
        let goal_met = output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap();
        assert!(!goal_met);
    }

    #[tokio::test]
    async fn test_evaluate_uses_goal_check_prompt() {
        let responses = vec![GenerateResponse {
            text: "YES, done.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("eval-custom-prompt".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("Test message".into()))
            .await
            .unwrap();

        let custom_prompt = "Is the task complete? Answer YES or NO.";
        let step = drift_core::workflow::Step {
            id: "eval_step".to_string(),
            step_type: StepType::Evaluate,
            config: serde_json::json!({
                "goal_check_prompt": custom_prompt,
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_evaluate(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "YES, done.");
        let goal_met = output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap();
        assert!(goal_met);
    }

    #[tokio::test]
    async fn test_evaluate_no_tool_calls_true() {
        let responses = vec![GenerateResponse {
            text: "YES, goal is met.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("eval-no-tool-calls-true".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("Test message".into()))
            .await
            .unwrap();

        let step = drift_core::workflow::Step {
            id: "eval_step".to_string(),
            step_type: StepType::Evaluate,
            config: serde_json::json!({
                "no_tool_calls": true,
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_evaluate(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "YES, goal is met.");
        let goal_met = output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap();
        assert!(goal_met);
    }

    #[tokio::test]
    async fn test_evaluate_no_tool_calls_false() {
        let responses = vec![GenerateResponse {
            text: "NO, goal is not met yet.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("eval-no-tool-calls-false".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("Test message".into()))
            .await
            .unwrap();

        let step = drift_core::workflow::Step {
            id: "eval_step".to_string(),
            step_type: StepType::Evaluate,
            config: serde_json::json!({
                "no_tool_calls": false,
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_evaluate(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "NO, goal is not met yet.");
        let goal_met = output.data.get("goal_met").and_then(|v| v.as_bool()).unwrap();
        assert!(!goal_met);
    }

    // ========================================================================
    // Workflow E2E Test with MockProvider
    // ========================================================================

    #[tokio::test]
    async fn test_workflow_mock_e2e() {
        let responses = vec![
            GenerateResponse {
                text: "Let me check something.".to_string(),
                tool_calls: vec![ToolCall {
                    name: "mock_tool".to_string(),
                    arguments: serde_json::json!({"action": "check"}),
                    id: Some("call-1".to_string()),
                }],
                is_finished: false,
                ..Default::default()
            },
            GenerateResponse {
                text: "Now let me write the result.".to_string(),
                tool_calls: vec![ToolCall {
                    name: "mock_tool".to_string(),
                    arguments: serde_json::json!({"action": "write"}),
                    id: Some("call-2".to_string()),
                }],
                is_finished: false,
                ..Default::default()
            },
            GenerateResponse {
                text: "Task completed successfully. All operations passed.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
        ];

        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let mut tool_registry = ToolRegistry::new();
        tool_registry.register("mock_tool", MockTool);

        let state = ServerState {
            provider,
            tool_registry: Arc::new(tool_registry),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let yaml = r#"
name: e2e_mock_test
description: E2E test with MockProvider
globals:
  tools: [mock_tool]
  max_tool_iterations: 3
steps:
  - id: init
    type: initialize
    config:
      goal: "Complete the task successfully"
    transitions:
      - condition: on_complete
        next: agent
  - id: agent
    type: agent_turn
    config:
      tools: [mock_tool]
      max_tool_iterations: 3
    transitions:
      - condition: on_complete
        next: end
"#;
        state
            .session_manager
            .create_session_with_id("e2e-test-session", "e2e-test".to_string())
            .await;

        let wf: WorkflowDefinition = WorkflowDefinition::from_yaml(yaml).unwrap();

        let result = AcpServer::run_workflow(state, "e2e-test-session", &wf, None).await;

        assert!(result.is_ok(), "E2E workflow should complete: {:?}", result.err());
        let text = result.unwrap();
        assert!(
            text.contains("Task completed successfully"),
            "Final response should contain expected text, got: {}",
            text
        );
    }

    // ========================================================================
    // Test handle_prompt_request with workflow
    // ========================================================================

    #[tokio::test]
    async fn test_handle_prompt_request_with_workflow() {
        let responses = vec![GenerateResponse {
            text: "Workflow test completed.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];

        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let mut tool_registry = ToolRegistry::new();
        tool_registry.register("mock_tool", MockTool);

        let session_manager = make_session_manager();

        // Create workflow definition
        let yaml = r#"
name: test_handle_prompt_workflow
description: Test handle_prompt_request with workflow
globals:
  tools: [mock_tool]
  max_tool_iterations: 3
steps:
  - id: init
    type: initialize
    config:
      goal: "Test handle_prompt_request workflow"
    transitions:
      - condition: on_complete
        next: agent
  - id: agent
    type: agent_turn
    config:
      tools: [mock_tool]
      max_tool_iterations: 3
    transitions:
      - condition: on_complete
        next: end
"#;
        let wf = WorkflowDefinition::from_yaml(yaml).unwrap();

        // Create session with specific ID and workflow
        let session_id_str = "test-handle-prompt-workflow-session";
        let session_id = DriftSessionId(session_id_str.to_string());
        session_manager
            .create_session_with_id_and_workflow(
                session_id_str,
                "Test Session".to_string(),
                wf.clone(),
            )
            .await;

        let state = ServerState {
            provider,
            tool_registry: Arc::new(tool_registry),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::new(make_session_manager()),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        // Verify the session has the workflow
        let session = session_manager.get_session(&session_id).await.unwrap();
        assert!(session.workflow.is_some());

        // Test that we can call run_workflow (we don't need to fully test handle_prompt_request's ACP parts)
        let result = AcpServer::run_workflow(state, session_id_str, &wf, None).await;
        assert!(result.is_ok());
    }

    // ========================================================================
    // Step-Level Timeout Tests
    // ========================================================================

    fn make_timeout_server_state() -> ServerState {
        let responses = vec![GenerateResponse {
            text: "dummy".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        }
    }

    // ========================================================================
    // provider/set Tests
    // ========================================================================

    fn provider_set_request(params: serde_json::Value) -> agent_client_protocol::UntypedMessage {
        agent_client_protocol::UntypedMessage::new(crate::provider_set::PROVIDER_SET_METHOD, params)
            .expect("serialize provider/set params")
    }

    #[tokio::test]
    async fn provider_set_switches_provider_and_reports_ok() {
        let state = make_timeout_server_state();
        let request = provider_set_request(serde_json::json!({
            "sessionId": "s1",
            "providerType": "deepseek",
            "model": "deepseek-chat",
            "apiKey": "sk-test",
        }));
        let result = crate::provider_set::handle_request(&state, request)
            .await
            .expect("provider/set must succeed");
        assert_eq!(result["ok"], serde_json::json!(true));
        assert_eq!(result["sessionId"], serde_json::json!("s1"));
        assert_eq!(result["providerType"], serde_json::json!("deepseek"));
        assert_eq!(result["model"], serde_json::json!("deepseek-chat"));
    }

    /// Regression test: `provider/set` must install an override reachable
    /// via `AcpServer::effective_provider`/`build_session_metadata_meta`
    /// for *exactly* the requested session, and must leave a second,
    /// unrelated session completely untouched (no override at all, still
    /// reporting the server's startup default) -- otherwise `/metadata`
    /// and `initialize`'s `_meta.model` would either report stale values
    /// or leak one session's switch onto another's.
    #[tokio::test]
    async fn provider_set_installs_a_session_scoped_override_only() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session_a) = make_state_with_persisted_session(dir.path()).await;
        let session_b = state.session_manager.create_session("Session B".to_string()).await;
        *state.model.write().await = "startup-default-model".to_string();

        let request = provider_set_request(serde_json::json!({
            "sessionId": session_a.id.0,
            "providerType": "deepseek",
            "model": "deepseek-v4-flash",
            "apiKey": "sk-test-9f2c",
        }));
        crate::provider_set::handle_request(&state, request)
            .await
            .expect("provider/set must succeed");

        let meta_a = AcpServer::build_session_metadata_meta(&state, &session_a.id.0).await;
        assert_eq!(meta_a["model"], serde_json::json!("deepseek-v4-flash"));
        assert_eq!(meta_a["apiKeySuffix"], serde_json::json!("9f2c"));

        let meta_b = AcpServer::build_session_metadata_meta(&state, &session_b.id.0).await;
        assert_eq!(
            meta_b["model"],
            serde_json::json!("startup-default-model"),
            "an unrelated session must keep reporting the server's startup default, \
             not session A's override"
        );
        assert_eq!(meta_b["apiKeySuffix"], serde_json::Value::Null);
    }

    /// End-to-end regression test (beyond just the metadata bookkeeping
    /// above): a session with a `provider/set` override installed must
    /// actually *generate* through that override's provider, and a session
    /// with none must keep generating through the server's startup
    /// default -- proven by giving each provider a distinguishable canned
    /// response and running a real turn on both sessions.
    #[tokio::test]
    async fn effective_provider_is_used_for_generation_not_just_reported_in_metadata() {
        let default_provider = MockProvider::new(vec![text_only_response("FROM_DEFAULT")]);
        let state = make_state_with_parts(
            Arc::new(Mutex::new(default_provider)) as Arc<Mutex<dyn TextGenerator>>,
            Arc::new(ToolRegistry::new()),
            Arc::new(McpClientManager::new()),
        );

        let session_with_override = session_with_user_message(&state, "has-override").await;
        let session_without_override = session_with_user_message(&state, "no-override").await;

        let override_provider = MockProvider::new(vec![text_only_response("FROM_OVERRIDE")]);
        state.provider_overrides.lock().await.insert(
            session_with_override.0.clone(),
            SessionProviderOverride {
                provider: Arc::new(Mutex::new(override_provider)) as Arc<Mutex<dyn TextGenerator>>,
                model: "overridden-model".to_string(),
                api_key_suffix: None,
                requires_reasoning_content: false,
            },
        );

        let overridden_result = AcpServer::run_tool_calling_loop(
            state.clone(),
            &session_with_override,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("turn on the overridden session must succeed");
        assert_eq!(overridden_result, "FROM_OVERRIDE");

        let default_result = AcpServer::run_tool_calling_loop(
            state.clone(),
            &session_without_override,
            None,
            None,
            None,
            None,
        )
        .await
        .expect("turn on the non-overridden session must succeed");
        assert_eq!(default_result, "FROM_DEFAULT");
    }

    /// The actual bug this fixes: a session whose provider was switched to
    /// one with a DIFFERENT `requires_reasoning_content` requirement than
    /// the server's own startup default must shape its replayed
    /// assistant/tool-call history using its OWN override's requirement,
    /// not the server-wide default -- e.g. a server started against a
    /// DeepSeek-shaped default (`requires_reasoning_content: true`)
    /// delegating to a provider that does NOT require the field would
    /// otherwise keep forcing it on, corrupting that session's history and
    /// failing later requests with an HTTP 400 from the actual (non-
    /// DeepSeek) provider.
    #[tokio::test]
    async fn effective_requires_reasoning_content_uses_the_sessions_own_override_not_the_server_default()
     {
        let default_provider = MockProvider::new(vec![]);
        let mut state = make_state_with_parts(
            Arc::new(Mutex::new(default_provider)) as Arc<Mutex<dyn TextGenerator>>,
            Arc::new(ToolRegistry::new()),
            Arc::new(McpClientManager::new()),
        );
        // Simulates a server started against a DeepSeek-shaped default.
        state.requires_reasoning_content_field = true;

        let session_with_override = session_with_user_message(&state, "override-rrc").await;
        let session_without_override = session_with_user_message(&state, "no-override-rrc").await;

        let override_provider = MockProvider::new(vec![]);
        state.provider_overrides.lock().await.insert(
            session_with_override.0.clone(),
            SessionProviderOverride {
                provider: Arc::new(Mutex::new(override_provider)) as Arc<Mutex<dyn TextGenerator>>,
                model: "overridden-model".to_string(),
                api_key_suffix: None,
                requires_reasoning_content: false,
            },
        );

        assert!(
            !AcpServer::effective_requires_reasoning_content(&state, &session_with_override).await,
            "a session with an override must use ITS OWN requires_reasoning_content, not the \
             server's startup default"
        );
        assert!(
            AcpServer::effective_requires_reasoning_content(&state, &session_without_override)
                .await,
            "a session with no override must fall back to the server's startup default"
        );
    }

    #[tokio::test]
    async fn provider_set_accepts_arbitrary_base_url() {
        // drift is a pure passthrough: any absolute http(s) base URL is
        // accepted verbatim, regardless of provider type.
        let state = make_timeout_server_state();
        let request = provider_set_request(serde_json::json!({
            "sessionId": "s1",
            "providerType": "deepseek",
            "model": "deepseek-chat",
            "apiKey": "sk-test",
            "baseUrl": "http://anything.example.com",
        }));
        let result = crate::provider_set::handle_request(&state, request)
            .await
            .expect("any absolute http(s) base_url must be accepted");
        assert_eq!(result["ok"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn provider_set_rejects_missing_fields() {
        let state = make_timeout_server_state();
        let request = provider_set_request(serde_json::json!({
            "sessionId": "s1",
            "providerType": "deepseek",
            "model": "deepseek-chat",
        }));
        assert!(crate::provider_set::handle_request(&state, request).await.is_err());
    }

    #[tokio::test]
    async fn provider_set_rejects_missing_session_id() {
        let state = make_timeout_server_state();
        let request = provider_set_request(serde_json::json!({
            "providerType": "deepseek",
            "model": "deepseek-chat",
            "apiKey": "sk-test",
        }));
        let err = crate::provider_set::handle_request(&state, request)
            .await
            .expect_err("missing sessionId must be rejected");
        assert!(err.to_string().contains("sessionId"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn provider_set_rejects_unknown_provider_type() {
        let state = make_timeout_server_state();
        let request = provider_set_request(serde_json::json!({
            "sessionId": "s1",
            "providerType": "acme-llm",
            "model": "acme-1",
            "apiKey": "sk-test",
        }));
        let err = crate::provider_set::handle_request(&state, request)
            .await
            .expect_err("unknown provider type must be rejected");
        assert!(err.to_string().contains("not supported"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn provider_set_custom_base_url_with_headers_is_accepted() {
        // A caller-chosen base URL plus caller-supplied custom headers is a
        // valid switch: drift forwards both verbatim and interprets neither.
        let state = make_timeout_server_state();
        let request = provider_set_request(serde_json::json!({
            "sessionId": "s1",
            "providerType": "deepseek",
            "model": "deepseek-chat",
            "apiKey": "sk-test",
            "baseUrl": "https://gateway.example.com/llm",
            "headers": {
                "X-Agent-Id": "lesson-planner",
                "X-Custom": "y",
            },
        }));
        let result = crate::provider_set::handle_request(&state, request)
            .await
            .expect("custom base URL with headers must succeed");
        assert_eq!(result["ok"], serde_json::json!(true));
    }

    #[tokio::test]
    async fn provider_set_rejects_malformed_base_url() {
        // Only malformed base URLs (non-absolute, non-http(s)) are rejected.
        let state = make_timeout_server_state();
        let request = provider_set_request(serde_json::json!({
            "sessionId": "s1",
            "providerType": "deepseek",
            "model": "deepseek-chat",
            "apiKey": "sk-test",
            "baseUrl": "file:///etc/passwd",
        }));
        let err = crate::provider_set::handle_request(&state, request)
            .await
            .expect_err("malformed base_url must be rejected");
        assert!(err.to_string().contains("invalid"), "unexpected error: {err}");
    }

    #[tokio::test]
    async fn ensure_session_injects_active_system_prompt() {
        let mock = MockProvider::new(vec![]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        let session_manager = make_session_manager();
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: "AGENT-PROMPT-XYZ".to_string(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        AcpServer::ensure_session(&state, "sess-inject").await;
        let msgs =
            session_manager.get_messages(&DriftSessionId("sess-inject".to_string())).await.unwrap();
        match &msgs[0] {
            Message::System(s) => assert!(format!("{:?}", s.content).contains("AGENT-PROMPT-XYZ")),
            other => panic!("expected first message to be System, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn build_default_system_prompt_matches_what_a_fresh_session_gets() {
        // The revert-to-default path (a blank `system_prompt` value in
        // session/set_config_option) must reproduce exactly what
        // handle_new_session injects for a brand-new session -- not some
        // other, looser composition -- so "clearing an override" and "never
        // having set one" are indistinguishable to the model.
        let mock = MockProvider::new(vec![]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        let session_manager = make_session_manager();
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: "BUILTIN-BASE-PROMPT".to_string(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let default_prompt = AcpServer::build_default_system_prompt(&state).await;
        assert!(default_prompt.contains("BUILTIN-BASE-PROMPT"));
        assert!(!default_prompt.trim().is_empty());

        // Simulate the empty-value revert: switch a session onto some
        // custom override, then revert it, and confirm the message content
        // matches build_default_system_prompt's output exactly (this is
        // what handle_set_config_option does internally for a blank value).
        let session = session_manager.create_session("t".to_string()).await;
        session_manager.switch_system_prompt(&session.id, "CUSTOM OVERRIDE").await.unwrap();
        session_manager.switch_system_prompt(&session.id, &default_prompt).await.unwrap();

        let msgs = session_manager.get_messages(&session.id).await.unwrap();
        match &msgs[0] {
            Message::System(s) => assert_eq!(s.content.to_string(), default_prompt),
            other => panic!("expected first message to be System, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn ensure_session_injects_active_system_prompt_workflow_branch() {
        let yaml = r#"
name: inject_workflow_test
description: workflow-branch injection test
globals:
  tools: [mock_tool]
  max_tool_iterations: 3
steps:
  - id: init
    type: initialize
    config:
      goal: "Complete the task successfully"
    transitions:
      - condition: on_complete
        next: end
"#;
        let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
        let mock = MockProvider::new(vec![]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        let session_manager = make_session_manager();
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: make_acp_binding(),
            workflow_definition: Some(wf),
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: "WORKFLOW-AGENT-PROMPT".to_string(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        AcpServer::ensure_session(&state, "sess-wf-inject").await;
        let msgs = session_manager
            .get_messages(&DriftSessionId("sess-wf-inject".to_string()))
            .await
            .unwrap();
        match &msgs[0] {
            Message::System(s) => {
                assert!(format!("{:?}", s.content).contains("WORKFLOW-AGENT-PROMPT"))
            }
            other => panic!("expected first message to be System, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_step_timeout_triggered() {
        let state = make_timeout_server_state();
        let yaml = r#"
name: timeout_triggered_test
steps:
  - id: s1
    type: shell_command
    config:
      command: "sleep"
      args: ["2"]
      timeout_seconds: 1
    transitions:
      - condition: on_complete
        next: end
"#;
        state.session_manager.create_session_with_id("timeout-trigger", "test".to_string()).await;
        let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
        let result = AcpServer::run_workflow(state, "timeout-trigger", &wf, None).await;
        assert!(result.is_ok(), "workflow should complete even on timeout: {:?}", result.err());
        let text = result.unwrap();
        assert!(
            text.to_lowercase().contains("timeout"),
            "output should contain 'timeout', got: {}",
            text
        );
        assert!(
            text.contains("after 1s"),
            "timeout message should mention 1 second, got: {}",
            text
        );
    }

    #[tokio::test]
    async fn test_step_timeout_transition() {
        let state = make_timeout_server_state();
        let yaml = r#"
name: timeout_transition_test
steps:
  - id: s1
    type: shell_command
    config:
      command: "sleep"
      args: ["2"]
      timeout_seconds: 1
    transitions:
      - condition: on_timeout
        next: end
      - condition: on_complete
        next: end
"#;
        state
            .session_manager
            .create_session_with_id("timeout-transition", "test".to_string())
            .await;
        let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
        let result = AcpServer::run_workflow(state, "timeout-transition", &wf, None).await;
        assert!(result.is_ok(), "workflow should end via on_timeout: {:?}", result.err());
        let text = result.unwrap();
        assert!(
            text.to_lowercase().contains("timeout"),
            "output should contain 'timeout' when on_timeout transition fires, got: {}",
            text
        );
    }

    #[tokio::test]
    async fn test_step_timeout_override() {
        let state = make_timeout_server_state();
        let yaml = r#"
name: timeout_override_test
globals:
  timeout_seconds: 300
steps:
  - id: s1
    type: shell_command
    config:
      command: "sleep"
      args: ["5"]
      timeout_seconds: 1
    transitions:
      - condition: on_complete
        next: end
"#;
        state.session_manager.create_session_with_id("timeout-override", "test".to_string()).await;
        let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
        let start = std::time::Instant::now();
        let result = AcpServer::run_workflow(state, "timeout-override", &wf, None).await;
        let elapsed = start.elapsed();
        assert!(
            result.is_ok(),
            "workflow should complete when step-level timeout overrides global: {:?}",
            result.err()
        );
        let text = result.unwrap();
        assert!(
            text.to_lowercase().contains("timeout"),
            "output should indicate timeout, got: {}",
            text
        );
        // Step-level timeout (1s) should take effect, not global (300s).
        assert!(
            text.contains("after 1s"),
            "should reflect step-level timeout of 1s, not global 300s, got: {}",
            text
        );
        assert!(
            elapsed < std::time::Duration::from_secs(10),
            "step-level timeout should fire quickly (took {:?})",
            elapsed
        );
    }

    // ========================================================================
    // Max Iterations Tests
    // ========================================================================

    #[tokio::test]
    async fn test_max_iterations_enforced() {
        let responses = vec![
            GenerateResponse {
                text: "Working on it.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "NO, not done yet.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "Still working.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "NO, still not done.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "Final attempt.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
        ];

        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let yaml = r#"
name: max_iterations_test
description: Test max_iterations enforcement on evaluate step
steps:
  - id: init
    type: initialize
    config:
      goal: "Test max iterations"
    transitions:
      - condition: on_complete
        next: agent
  - id: agent
    type: agent_turn
    config: {}
    transitions:
      - condition: on_complete
        next: evaluate
  - id: evaluate
    type: evaluate
    config:
      max_iterations: 2
      goal_check_prompt: "Is the goal met?"
    transitions:
      - condition: terminated
        next: end
      - condition: continue
        next: agent
"#;
        state.session_manager.create_session_with_id("max-iter-test", "test".to_string()).await;
        let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
        let result = AcpServer::run_workflow(state, "max-iter-test", &wf, None).await;

        assert!(result.is_ok(), "Workflow should complete: {:?}", result.err());
        let text = result.unwrap();
        assert!(
            text.contains("max_iterations (2) reached"),
            "Should terminate due to max_iterations, got: {}",
            text
        );
    }

    #[tokio::test]
    async fn test_max_iterations_none_unlimited() {
        let responses = vec![
            GenerateResponse {
                text: "Step 1 done.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "NO, not done.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "Step 2 done.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "NO, still not done.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "Step 3 done.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "YES, goal met now.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
        ];

        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let yaml = r#"
name: max_iterations_none_test
description: Test no max_iterations means unlimited
steps:
  - id: init
    type: initialize
    config:
      goal: "Test unlimited iterations"
    transitions:
      - condition: on_complete
        next: agent
  - id: agent
    type: agent_turn
    config: {}
    transitions:
      - condition: on_complete
        next: evaluate
  - id: evaluate
    type: evaluate
    config:
      goal_check_prompt: "Is the goal met?"
    transitions:
      - condition: terminated
        next: end
      - condition: continue
        next: agent
"#;
        state
            .session_manager
            .create_session_with_id("max-iter-none-test", "test".to_string())
            .await;
        let wf = WorkflowDefinition::from_yaml(yaml).unwrap();
        let result = AcpServer::run_workflow(state, "max-iter-none-test", &wf, None).await;

        assert!(result.is_ok(), "Workflow should complete: {:?}", result.err());
        let text = result.unwrap();
        assert!(
            !text.contains("max_iterations"),
            "Should NOT mention max_iterations, got: {}",
            text
        );
        assert!(
            text.contains("YES, goal met now."),
            "Should complete when LLM says YES, got: {}",
            text
        );
    }

    // ========================================================================
    // WorkflowGlobals Tests
    // ========================================================================

    #[tokio::test]
    async fn test_agent_turn_uses_globals_tools() {
        struct AllowedTool;
        impl DriftTool for AllowedTool {
            fn name(&self) -> &str {
                "allowed_tool"
            }
            fn description(&self) -> &str {
                "Allowed tool"
            }
            fn execute(
                &self,
                input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                Ok(serde_json::json!({ "allowed": true, "input": input }))
            }
        }

        struct ForbiddenTool;
        impl DriftTool for ForbiddenTool {
            fn name(&self) -> &str {
                "forbidden_tool"
            }
            fn description(&self) -> &str {
                "Forbidden tool"
            }
            fn execute(
                &self,
                _input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                Ok(serde_json::json!({ "forbidden": true }))
            }
        }

        let responses = vec![GenerateResponse {
            text: "Testing tools.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let mut tool_registry = ToolRegistry::new();
        tool_registry.register("allowed_tool", AllowedTool);
        tool_registry.register("forbidden_tool", ForbiddenTool);

        let state = ServerState {
            provider,
            tool_registry: Arc::new(tool_registry),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("globals-tools-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("Test message".into()))
            .await
            .unwrap();

        let step = drift_core::workflow::Step {
            id: "agent_step".to_string(),
            step_type: StepType::AgentTurn,
            config: serde_json::json!({}),
            transitions: vec![],
        };

        let globals = WorkflowGlobals {
            tools: Some(vec!["allowed_tool".to_string()]),
            max_tool_iterations: None,
            timeout_seconds: None,
        };

        let result =
            AcpServer::execute_agent_turn(&state, &session_id, &step, &globals, None).await;
        assert!(result.is_ok());

        let all_tools = state.tool_registry.list();
        assert_eq!(all_tools.len(), 2);
        assert!(all_tools.contains(&"allowed_tool".to_string()));
        assert!(all_tools.contains(&"forbidden_tool".to_string()));

        let filter = globals.tools.unwrap();
        assert_eq!(filter.len(), 1);
        assert!(filter.contains(&"allowed_tool".to_string()));
        assert!(!filter.contains(&"forbidden_tool".to_string()));
    }

    #[tokio::test]
    async fn test_agent_turn_uses_globals_max_tool_iterations() {
        let responses = vec![
            GenerateResponse {
                text: "Iteration 1.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "Iteration 2.".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            },
        ];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("globals-max-iter-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("Test message".into()))
            .await
            .unwrap();

        let step = drift_core::workflow::Step {
            id: "agent_step".to_string(),
            step_type: StepType::AgentTurn,
            config: serde_json::json!({}),
            transitions: vec![],
        };

        let globals =
            WorkflowGlobals { tools: None, max_tool_iterations: Some(15), timeout_seconds: None };

        let result =
            AcpServer::execute_agent_turn(&state, &session_id, &step, &globals, None).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "Iteration 1.");

        state
            .session_manager
            .add_message(&session_id, Message::User("Second test message".into()))
            .await
            .unwrap();

        let step_with_override = drift_core::workflow::Step {
            id: "agent_step_override".to_string(),
            step_type: StepType::AgentTurn,
            config: serde_json::json!({ "max_tool_iterations": 20 }),
            transitions: vec![],
        };

        let result2 =
            AcpServer::execute_agent_turn(&state, &session_id, &step_with_override, &globals, None)
                .await;
        assert!(result2.is_ok());
        let output2 = result2.unwrap();
        assert!(output2.success);
        assert_eq!(output2.text, "Iteration 2.");
    }

    #[tokio::test]
    async fn test_execute_step_passes_globals() {
        let responses = vec![GenerateResponse {
            text: "Step completed.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("execute-step-globals-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("Test message".into()))
            .await
            .unwrap();

        let agent_step = drift_core::workflow::Step {
            id: "agent_step".to_string(),
            step_type: StepType::AgentTurn,
            config: serde_json::json!({}),
            transitions: vec![],
        };

        let globals = WorkflowGlobals {
            tools: Some(vec!["file_read".to_string(), "file_write".to_string()]),
            max_tool_iterations: Some(10),
            timeout_seconds: None,
        };

        let result =
            AcpServer::execute_step(&state, &session_id, &agent_step, &globals, None).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.step_id, "agent_step");

        let init_step = drift_core::workflow::Step {
            id: "init_step".to_string(),
            step_type: StepType::Initialize,
            config: serde_json::json!({ "goal": "Test goal" }),
            transitions: vec![],
        };

        let result2 =
            AcpServer::execute_step(&state, &session_id, &init_step, &globals, None).await;
        assert!(result2.is_ok());
        let output2 = result2.unwrap();
        assert!(output2.success);
        assert_eq!(output2.step_id, "init_step");
    }

    // ========================================================================
    // Initialize Step Tests
    // ========================================================================

    #[tokio::test]
    async fn test_initialize_adds_messages_to_session() {
        let responses = vec![];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("init-adds-messages".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;

        let step = drift_core::workflow::Step {
            id: "init_step".to_string(),
            step_type: StepType::Initialize,
            config: serde_json::json!({ "goal": "Test goal" }),
            transitions: vec![],
        };

        let result = AcpServer::execute_initialize(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert!(output.text.contains("Test goal"));

        let messages = state.session_manager.get_messages(&session_id).await.unwrap();
        assert_eq!(messages.len(), 2);

        match &messages[1] {
            Message::User(user_msg) => {
                assert!(user_msg.content.contains("Test goal"));
            }
            _ => panic!("Expected User message at index 1"),
        }
    }

    #[tokio::test]
    async fn test_initialize_custom_system_prompt() {
        let responses = vec![];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("init-custom-system-prompt".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;

        let step = drift_core::workflow::Step {
            id: "init_step".to_string(),
            step_type: StepType::Initialize,
            config: serde_json::json!({
                "goal": "Test",
                "system_prompt": "Custom system instruction"
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_initialize(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);

        let messages = state.session_manager.get_messages(&session_id).await.unwrap();
        assert_eq!(messages.len(), 2);

        match &messages[0] {
            Message::System(sys_msg) => {
                assert!(sys_msg.content.contains("Custom system instruction"));
            }
            _ => panic!("Expected System message at index 0"),
        }
    }

    // ========================================================================
    // `initialize` client-declared extension-tools `_meta` resolution
    // ========================================================================
    //
    // Regression coverage for a real interop bug: the reference
    // `acp-go-sdk` places a client's declared `clientTools` array under
    // `clientCapabilities._meta.clientTools`, but `handle_initialize` used
    // to only ever look at the request's own top-level `_meta.clientTools`
    // -- a path no real client actually sent, so `client_ext_tools` was
    // always empty regardless of session state, config, or anything else.

    fn init_request_with_meta(
        meta: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> InitializeRequest {
        InitializeRequest::new(1.into()).meta(meta)
    }

    fn init_request_with_capability_meta(
        meta: Option<serde_json::Map<String, serde_json::Value>>,
    ) -> InitializeRequest {
        InitializeRequest::new(1.into()).client_capabilities(
            agent_client_protocol::schema::v1::ClientCapabilities::new().meta(meta),
        )
    }

    fn client_tools_meta(names: &[&str]) -> serde_json::Map<String, serde_json::Value> {
        let mut meta = serde_json::Map::new();
        meta.insert(
            "clientTools".to_string(),
            serde_json::Value::Array(
                names.iter().map(|n| serde_json::json!({ "name": n, "description": "" })).collect(),
            ),
        );
        meta
    }

    #[test]
    fn client_ext_tools_meta_source_prefers_client_capabilities_meta() {
        // This is the real client shape (acp-go-sdk): clientTools lives
        // under clientCapabilities._meta, not the request's own top-level
        // _meta.
        let req = init_request_with_capability_meta(Some(client_tools_meta(&["_screenshot"])));
        let resolved = AcpServer::client_ext_tools_meta_source(&req);
        let tools = drift_tools::parse_client_ext_tools(resolved);
        assert_eq!(tools.len(), 1, "must resolve clientTools from clientCapabilities._meta");
        assert_eq!(tools[0].name, "_screenshot");
    }

    #[test]
    fn client_ext_tools_meta_source_falls_back_to_top_level_meta() {
        // A client following the alternate (top-level _meta) placement must
        // still work.
        let req = init_request_with_meta(Some(client_tools_meta(&["_legacy"])));
        let resolved = AcpServer::client_ext_tools_meta_source(&req);
        let tools = drift_tools::parse_client_ext_tools(resolved);
        assert_eq!(tools.len(), 1, "must fall back to the request's own top-level _meta");
        assert_eq!(tools[0].name, "_legacy");
    }

    #[test]
    fn client_ext_tools_meta_source_prefers_capabilities_meta_when_both_present() {
        let mut req = init_request_with_capability_meta(Some(client_tools_meta(&["_from_caps"])));
        req.meta = Some(client_tools_meta(&["_from_top_level"]));
        let resolved = AcpServer::client_ext_tools_meta_source(&req);
        let tools = drift_tools::parse_client_ext_tools(resolved);
        assert_eq!(tools.len(), 1);
        assert_eq!(
            tools[0].name, "_from_caps",
            "clientCapabilities._meta must win when both are present"
        );
    }

    #[test]
    fn client_ext_tools_meta_source_is_none_when_neither_present() {
        let req = init_request_with_meta(None);
        assert!(AcpServer::client_ext_tools_meta_source(&req).is_none());
    }

    #[tokio::test]
    async fn handle_initialize_populates_client_ext_tools_from_client_capabilities_meta() {
        let responses = vec![];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        // Real-client shape: clientTools under clientCapabilities._meta.
        let req = init_request_with_capability_meta(Some(client_tools_meta(&["_screenshot"])));
        let ext_tools =
            drift_tools::parse_client_ext_tools(AcpServer::client_ext_tools_meta_source(&req));
        *state.client_ext_tools.write().await = ext_tools;

        let declared = state.client_ext_tools.read().await.clone();
        assert_eq!(
            declared.len(),
            1,
            "handle_initialize's resolution must populate client_ext_tools from \
             clientCapabilities._meta, matching the real acp-go-sdk client shape"
        );
        assert_eq!(declared[0].name, "_screenshot");
    }

    // ========================================================================
    // ShellCommand Step Tests
    // ========================================================================

    #[tokio::test]
    async fn test_shell_command_echo_stdout() {
        let step = drift_core::workflow::Step {
            id: "shell_echo".to_string(),
            step_type: StepType::ShellCommand,
            config: serde_json::json!({
                "command": "echo",
                "args": ["hello", "world"]
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_shell_command(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert!(output.text.contains("hello world"));
        assert_eq!(output.data["exit_code"], 0);
    }

    #[tokio::test]
    async fn test_shell_command_failure_captures_stderr() {
        let step = drift_core::workflow::Step {
            id: "shell_fail".to_string(),
            step_type: StepType::ShellCommand,
            config: serde_json::json!({
                "command": "sh",
                "args": ["-c", "echo error msg >&2 && exit 1"]
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_shell_command(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(!output.success);
        assert!(output.text.contains("error msg"));
        assert_eq!(output.data["exit_code"], 1);
    }

    #[tokio::test]
    async fn test_shell_command_missing_command_errors() {
        let step = drift_core::workflow::Step {
            id: "shell_missing".to_string(),
            step_type: StepType::ShellCommand,
            config: serde_json::json!({}),
            transitions: vec![],
        };

        let result = AcpServer::execute_shell_command(&step).await;
        assert!(result.is_err());
        match result.err().unwrap() {
            AcpServerError::InvalidRequest(msg) => {
                assert!(msg.contains("shell_command requires 'command'"));
            }
            e => panic!("Expected InvalidRequest error, got {:?}", e),
        }
    }

    // ========================================================================
    // HTTP Call Tests
    // ========================================================================

    #[tokio::test]
    async fn test_http_call_get_success() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/test"))
            .respond_with(ResponseTemplate::new(200).set_body_string("hello"))
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_get".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/test", mock_server.uri()),
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "hello");
        assert_eq!(output.data["status"], 200);
    }

    #[tokio::test]
    async fn test_http_call_post_with_body() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/echo"))
            .respond_with(|req: &Request| {
                let body = String::from_utf8_lossy(&req.body);
                ResponseTemplate::new(200).set_body_string(format!("echo: {}", body))
            })
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_post".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/echo", mock_server.uri()),
                "method": "POST",
                "body": "payload",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert!(output.text.contains("payload"));
    }

    #[tokio::test]
    async fn test_http_call_missing_url() {
        let step = drift_core::workflow::Step {
            id: "http_missing_url".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({}),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_err());
        match result.err().unwrap() {
            AcpServerError::InvalidRequest(msg) => {
                assert!(msg.contains("http_call requires 'url'"));
            }
            e => panic!("Expected InvalidRequest error, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_http_call_unsupported_method() {
        let step = drift_core::workflow::Step {
            id: "http_unsupported".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": "http://example.com/",
                "method": "TRACE",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_err());
        match result.err().unwrap() {
            AcpServerError::InvalidRequest(msg) => {
                assert!(msg.contains("unsupported"));
            }
            e => panic!("Expected InvalidRequest error, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_http_call_server_error() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/fail"))
            .respond_with(ResponseTemplate::new(500).set_body_string("server error"))
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_server_error".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/fail", mock_server.uri()),
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(!output.success);
        assert_eq!(output.text, "server error");
        assert_eq!(output.data["status"], 500);
    }

    #[tokio::test]
    async fn test_http_call_put_and_delete() {
        let mock_server = MockServer::start().await;

        Mock::given(method("PUT"))
            .and(path("/resource"))
            .respond_with(|req: &Request| {
                let body = String::from_utf8_lossy(&req.body);
                ResponseTemplate::new(200).set_body_string(format!("updated: {}", body))
            })
            .mount(&mock_server)
            .await;

        Mock::given(method("DELETE"))
            .and(path("/resource"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&mock_server)
            .await;

        let put_step = drift_core::workflow::Step {
            id: "http_put".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/resource", mock_server.uri()),
                "method": "PUT",
                "body": "new content",
            }),
            transitions: vec![],
        };

        let put_result = AcpServer::execute_http_call(&put_step).await;
        assert!(put_result.is_ok());
        let put_output = put_result.unwrap();
        assert!(put_output.success);
        assert!(put_output.text.contains("new content"));
        assert_eq!(put_output.data["status"], 200);

        let delete_step = drift_core::workflow::Step {
            id: "http_delete".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/resource", mock_server.uri()),
                "method": "DELETE",
            }),
            transitions: vec![],
        };

        let delete_result = AcpServer::execute_http_call(&delete_step).await;
        assert!(delete_result.is_ok());
        let delete_output = delete_result.unwrap();
        assert!(delete_output.success);
        assert_eq!(delete_output.data["status"], 204);
    }

    #[tokio::test]
    async fn test_http_call_connection_failure() {
        let step = drift_core::workflow::Step {
            id: "http_conn_fail".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": "http://127.0.0.1:1/nonexistent",
                "timeout_seconds": 1,
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_err());
        match result.err().unwrap() {
            AcpServerError::ToolError(msg) => {
                assert!(msg.contains("http call failed"));
            }
            e => panic!("Expected ToolError, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_http_call_with_headers() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/auth"))
            .and(wiremock::matchers::header("Authorization", "Bearer token123"))
            .and(wiremock::matchers::header("X-Custom-Header", "custom-value"))
            .respond_with(ResponseTemplate::new(200).set_body_string("authorized"))
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_headers".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/auth", mock_server.uri()),
                "headers": {
                    "Authorization": "Bearer token123",
                    "X-Custom-Header": "custom-value"
                }
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "authorized");
        assert_eq!(output.data["status"], 200);
    }

    #[tokio::test]
    async fn test_http_call_json_body() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/api"))
            .and(wiremock::matchers::header("Content-Type", "application/json"))
            .respond_with(|req: &Request| {
                let body: serde_json::Value = serde_json::from_slice(&req.body).unwrap();
                ResponseTemplate::new(201).set_body_json(serde_json::json!({
                    "received": body,
                    "success": true
                }))
            })
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_json".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/api", mock_server.uri()),
                "method": "POST",
                "body": {
                    "name": "test",
                    "value": 123,
                    "nested": {
                        "key": "data"
                    }
                }
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.data["status"], 201);

        let response_body: serde_json::Value = serde_json::from_str(&output.text).unwrap();
        assert_eq!(response_body["received"]["name"], "test");
        assert_eq!(response_body["received"]["value"], 123);
        assert_eq!(response_body["received"]["nested"]["key"], "data");
        assert_eq!(response_body["success"], true);
    }

    #[tokio::test]
    async fn test_http_call_patch_method() {
        let mock_server = MockServer::start().await;

        Mock::given(method("PATCH"))
            .and(path("/resource"))
            .respond_with(|req: &Request| {
                let body = String::from_utf8_lossy(&req.body);
                ResponseTemplate::new(200).set_body_string(format!("patched: {}", body))
            })
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_patch".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/resource", mock_server.uri()),
                "method": "PATCH",
                "body": "update content",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert!(output.text.contains("update content"));
        assert_eq!(output.data["status"], 200);
    }

    #[tokio::test]
    async fn test_http_call_head_method() {
        let mock_server = MockServer::start().await;

        Mock::given(method("HEAD"))
            .and(path("/resource"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Content-Length", "100")
                    .insert_header("ETag", "\"abc123\""),
            )
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_head".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/resource", mock_server.uri()),
                "method": "HEAD",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "");
        assert_eq!(output.data["status"], 200);
    }

    #[tokio::test]
    async fn test_http_call_options_method() {
        let mock_server = MockServer::start().await;

        Mock::given(method("OPTIONS"))
            .and(path("/resource"))
            .respond_with(
                ResponseTemplate::new(204)
                    .insert_header("Allow", "GET, POST, PUT, DELETE, OPTIONS")
                    .insert_header("Access-Control-Allow-Origin", "*"),
            )
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_options".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/resource", mock_server.uri()),
                "method": "OPTIONS",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.data["status"], 204);
    }

    #[tokio::test]
    async fn test_http_call_invalid_header_name() {
        let step = drift_core::workflow::Step {
            id: "http_invalid_header".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": "http://example.com/",
                "headers": {
                    "Invalid Header Name": "value"
                }
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_err());
        match result.err().unwrap() {
            AcpServerError::InvalidRequest(msg) => {
                assert!(msg.contains("invalid header name"));
            }
            e => panic!("Expected InvalidRequest, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_http_call_request_timeout() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/slow"))
            .respond_with(ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(2)))
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_timeout".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/slow", mock_server.uri()),
                "timeout_seconds": 1,
            }),
            transitions: vec![],
        };

        let start = std::time::Instant::now();
        let result = AcpServer::execute_http_call(&step).await;
        let elapsed = start.elapsed();

        assert!(result.is_err());
        match result.err().unwrap() {
            AcpServerError::ToolError(msg) => {
                assert!(msg.contains("http call failed"));
            }
            e => panic!("Expected ToolError, got {:?}", e),
        }
        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "Request should timeout in ~1s, took {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn test_http_call_redirect_2xx() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/redirect"))
            .respond_with(ResponseTemplate::new(299).set_body_string("late 2xx"))
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_299".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/redirect", mock_server.uri()),
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.data["status"], 299);
    }

    #[tokio::test]
    async fn test_http_call_client_error_4xx() {
        let mock_server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/forbidden"))
            .respond_with(ResponseTemplate::new(403).set_body_string("forbidden"))
            .mount(&mock_server)
            .await;

        let step = drift_core::workflow::Step {
            id: "http_403".to_string(),
            step_type: StepType::HttpCall,
            config: serde_json::json!({
                "url": format!("{}/forbidden", mock_server.uri()),
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_http_call(&step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(!output.success);
        assert_eq!(output.text, "forbidden");
        assert_eq!(output.data["status"], 403);
    }

    // ========================================================================
    // MCP Call Tests
    // ========================================================================

    struct MockMcpClientManager {
        preset_result: std::sync::Mutex<Option<Result<Value, drift_tools::McpError>>>,
        captured_tool_name: std::sync::Mutex<Option<String>>,
        captured_arguments: std::sync::Mutex<Option<Value>>,
    }

    impl MockMcpClientManager {
        fn new(result: Result<Value, drift_tools::McpError>) -> Self {
            Self {
                preset_result: std::sync::Mutex::new(Some(result)),
                captured_tool_name: std::sync::Mutex::new(None),
                captured_arguments: std::sync::Mutex::new(None),
            }
        }
    }

    impl McpClientProvider for MockMcpClientManager {
        fn execute_tool<'a>(
            &'a self,
            tool_name: &'a str,
            arguments: Value,
        ) -> Pin<Box<dyn Future<Output = Result<Value, drift_tools::McpError>> + Send + 'a>>
        {
            Box::pin(async move {
                *self.captured_tool_name.lock().unwrap() = Some(tool_name.to_string());
                *self.captured_arguments.lock().unwrap() = Some(arguments);
                self.preset_result.lock().unwrap().take().unwrap_or(Ok(Value::Null))
            })
        }

        fn list_tools_with_schema<'a>(
            &'a self,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Vec<drift_tools::McpToolInfo>, drift_tools::McpError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move { Ok(Vec::new()) })
        }

        fn connect_stdio<'a>(
            &'a self,
            _name: String,
            _command: String,
            _args: Vec<String>,
        ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
            Box::pin(async move { Ok(()) })
        }

        fn connect_http<'a>(
            &'a self,
            _name: String,
            _url: String,
            _auth_header: Option<String>,
        ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
            Box::pin(async move { Ok(()) })
        }

        fn disconnect<'a>(
            &'a self,
            _name: String,
        ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
            Box::pin(async move { Ok(()) })
        }
    }

    fn make_server_state_with_mcp(mock: MockMcpClientManager) -> ServerState {
        let mock_provider = MockProvider::new(vec![]);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock_provider));
        ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(mock),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        }
    }

    /// Mock that reports a fixed set of MCP tools and records connection
    /// requests, for exercising `build_llm_tool_list` and
    /// `connect_acp_mcp_servers`.
    struct RecordingMcpClient {
        tools: Vec<drift_tools::McpToolInfo>,
        stdio_connects: std::sync::Mutex<Vec<(String, String, Vec<String>)>>,
        http_connects: std::sync::Mutex<Vec<(String, String, Option<String>)>>,
        disconnects: std::sync::Mutex<Vec<String>>,
        /// Names whose connect attempts fail with `ClientError`, for
        /// exercising the connecting-queue retry path. Tests mutate this set
        /// between reconcile calls to simulate a server coming up.
        failing: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
        /// Names whose connect attempts never complete, for exercising the
        /// per-server connect timeout.
        hanging: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    }

    impl RecordingMcpClient {
        fn new(tools: Vec<drift_tools::McpToolInfo>) -> Self {
            Self {
                tools,
                stdio_connects: std::sync::Mutex::new(Vec::new()),
                http_connects: std::sync::Mutex::new(Vec::new()),
                disconnects: std::sync::Mutex::new(Vec::new()),
                failing: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
                hanging: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            }
        }

        fn connect_outcome(
            &self,
            name: &str,
        ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'static>>
        {
            if self.hanging.lock().unwrap().contains(name) {
                return Box::pin(std::future::pending());
            }
            let outcome = if self.failing.lock().unwrap().contains(name) {
                Err(drift_tools::McpError::ClientError(format!("{name} unavailable")))
            } else {
                Ok(())
            };
            Box::pin(async move { outcome })
        }
    }

    impl McpClientProvider for RecordingMcpClient {
        fn execute_tool<'a>(
            &'a self,
            _tool_name: &'a str,
            _arguments: Value,
        ) -> Pin<Box<dyn Future<Output = Result<Value, drift_tools::McpError>> + Send + 'a>>
        {
            Box::pin(async move { Ok(Value::Null) })
        }

        fn list_tools_with_schema<'a>(
            &'a self,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Vec<drift_tools::McpToolInfo>, drift_tools::McpError>>
                    + Send
                    + 'a,
            >,
        > {
            let tools = self.tools.clone();
            Box::pin(async move { Ok(tools) })
        }

        fn connect_stdio<'a>(
            &'a self,
            name: String,
            command: String,
            args: Vec<String>,
        ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
            self.stdio_connects.lock().unwrap().push((name.clone(), command, args));
            self.connect_outcome(&name)
        }

        fn connect_http<'a>(
            &'a self,
            name: String,
            url: String,
            auth_header: Option<String>,
        ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
            self.http_connects.lock().unwrap().push((name.clone(), url, auth_header));
            self.connect_outcome(&name)
        }

        fn disconnect<'a>(
            &'a self,
            name: String,
        ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
            self.disconnects.lock().unwrap().push(name);
            Box::pin(async move { Ok(()) })
        }
    }

    #[tokio::test]
    async fn build_llm_tool_list_merges_registry_and_mcp_tools() {
        let mcp_tools = vec![drift_tools::McpToolInfo {
            name: "files__read".to_string(),
            description: Some("Read".to_string()),
            input_schema: json!({"type": "object"}),
        }];
        let mock = RecordingMcpClient::new(mcp_tools);

        let mut registry = ToolRegistry::new();
        registry.register("directory_create", drift_tools::DirectoryCreateTool);
        let provider: Arc<Mutex<dyn TextGenerator>> =
            Arc::new(Mutex::new(MockProvider::new(vec![])));
        let state = ServerState {
            provider,
            tool_registry: Arc::new(registry),
            mcp_client_manager: Arc::new(mock),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let tool_list = AcpServer::build_llm_tool_list(&state, None, SessionContext::test()).await;
        let names: Vec<String> =
            tool_list.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect();
        assert!(
            names.contains(&"directory_create".to_string()),
            "registry tool present: {:?}",
            names
        );
        assert!(names.contains(&"files__read".to_string()), "mcp tool present: {:?}", names);
    }

    // ========================================================================
    // Unified LLM tool-list tests (registry + MCP, with optional name filter)
    // ========================================================================

    fn mcp_tool_info(name: &str) -> drift_tools::McpToolInfo {
        drift_tools::McpToolInfo {
            name: name.to_string(),
            description: Some(format!("{} tool", name)),
            input_schema: json!({"type": "object"}),
        }
    }

    fn make_state_with_parts(
        provider: Arc<Mutex<dyn TextGenerator>>,
        tool_registry: Arc<ToolRegistry>,
        mcp_client_manager: Arc<dyn McpClientProvider + Send + Sync>,
    ) -> ServerState {
        ServerState {
            provider,
            tool_registry,
            mcp_client_manager,
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        }
    }

    fn empty_mock_provider() -> Arc<Mutex<dyn TextGenerator>> {
        Arc::new(Mutex::new(MockProvider::new(vec![])))
    }

    /// Provider mock that records the tool names passed to
    /// `generate_text_with_tools` (`None` when no tools were given) and
    /// replays preset responses in order.
    type CapturedToolNames = Arc<std::sync::Mutex<Vec<Option<Vec<String>>>>>;

    struct ToolCapturingProvider {
        captured: CapturedToolNames,
        responses: std::sync::Mutex<Vec<GenerateResponse>>,
    }

    impl ToolCapturingProvider {
        fn new(responses: Vec<GenerateResponse>) -> (Self, CapturedToolNames) {
            let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
            (
                Self {
                    captured: Arc::clone(&captured),
                    responses: std::sync::Mutex::new(responses),
                },
                captured,
            )
        }

        fn next_response(&self) -> DriftProviderResult<GenerateResponse> {
            let mut responses = self.responses.lock().unwrap();
            if responses.is_empty() {
                return Err(DriftProviderError::InitializationError(
                    "no more mock responses".into(),
                ));
            }
            Ok(responses.remove(0))
        }
    }

    #[async_trait]
    impl TextGenerator for ToolCapturingProvider {
        async fn generate_text(
            &mut self,
            _messages: Messages,
        ) -> DriftProviderResult<GenerateResponse> {
            self.next_response()
        }

        async fn generate_text_with_tools(
            &mut self,
            _messages: Messages,
            tools: Option<ToolList>,
        ) -> DriftProviderResult<GenerateResponse> {
            let names = tools.map(|list| {
                list.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect::<Vec<_>>()
            });
            self.captured.lock().unwrap().push(names);
            self.next_response()
        }
    }

    /// MCP mock that lists preset tools and records `execute_tool` calls,
    /// returning a preset result.
    type ExecutedMcpCalls = Arc<std::sync::Mutex<Vec<(String, Value)>>>;

    struct ExecutingMcpClient {
        tools: Vec<drift_tools::McpToolInfo>,
        result: Value,
        executed: ExecutedMcpCalls,
    }

    impl ExecutingMcpClient {
        fn new(tools: Vec<drift_tools::McpToolInfo>, result: Value) -> (Self, ExecutedMcpCalls) {
            let executed = Arc::new(std::sync::Mutex::new(Vec::new()));
            (Self { tools, result, executed: Arc::clone(&executed) }, executed)
        }
    }

    impl McpClientProvider for ExecutingMcpClient {
        fn execute_tool<'a>(
            &'a self,
            tool_name: &'a str,
            arguments: Value,
        ) -> Pin<Box<dyn Future<Output = Result<Value, drift_tools::McpError>> + Send + 'a>>
        {
            self.executed.lock().unwrap().push((tool_name.to_string(), arguments));
            let result = self.result.clone();
            Box::pin(async move { Ok(result) })
        }

        fn list_tools_with_schema<'a>(
            &'a self,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Vec<drift_tools::McpToolInfo>, drift_tools::McpError>>
                    + Send
                    + 'a,
            >,
        > {
            let tools = self.tools.clone();
            Box::pin(async move { Ok(tools) })
        }

        fn connect_stdio<'a>(
            &'a self,
            _name: String,
            _command: String,
            _args: Vec<String>,
        ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
            Box::pin(async move { Ok(()) })
        }

        fn connect_http<'a>(
            &'a self,
            _name: String,
            _url: String,
            _auth_header: Option<String>,
        ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
            Box::pin(async move { Ok(()) })
        }

        fn disconnect<'a>(
            &'a self,
            _name: String,
        ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>> {
            Box::pin(async move { Ok(()) })
        }
    }

    fn agent_turn_step(config: serde_json::Value) -> drift_core::workflow::Step {
        drift_core::workflow::Step {
            id: "agent_step".to_string(),
            step_type: StepType::AgentTurn,
            config,
            transitions: vec![],
        }
    }

    fn no_globals() -> WorkflowGlobals {
        WorkflowGlobals { tools: None, max_tool_iterations: None, timeout_seconds: None }
    }

    async fn session_with_user_message(state: &ServerState, id: &str) -> DriftSessionId {
        let session_id = DriftSessionId(id.to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("Test message".into()))
            .await
            .unwrap();
        session_id
    }

    fn text_only_response(text: &str) -> GenerateResponse {
        GenerateResponse {
            text: text.to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn build_llm_tool_list_filter_applies_to_mcp_registry_and_special_tools() {
        let mcp = RecordingMcpClient::new(vec![
            mcp_tool_info("contexts__status"),
            mcp_tool_info("files__read"),
        ]);
        let mut registry = ToolRegistry::new();
        registry.register("directory_create", drift_tools::DirectoryCreateTool);
        registry.register("mock_tool", MockTool);
        let state = make_state_with_parts(empty_mock_provider(), Arc::new(registry), Arc::new(mcp));

        let filter = vec!["contexts__status".to_string(), "mock_tool".to_string()];
        let tool_list =
            AcpServer::build_llm_tool_list(&state, Some(&filter), SessionContext::test()).await;
        let names: Vec<String> =
            tool_list.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect();

        assert!(
            names.contains(&"contexts__status".to_string()),
            "named MCP tool included: {:?}",
            names
        );
        assert!(
            names.contains(&"mock_tool".to_string()),
            "named registry tool included: {:?}",
            names
        );
        assert!(
            !names.contains(&"files__read".to_string()),
            "unnamed MCP tool excluded: {:?}",
            names
        );
        assert!(
            !names.contains(&"directory_create".to_string()),
            "unnamed registry tool excluded: {:?}",
            names
        );
        assert!(
            !names.contains(&drift_tools::ASK_USER_TOOL_NAME.to_string()),
            "special tools excluded by filter: {:?}",
            names
        );
        assert_eq!(names.len(), 2);
    }

    #[tokio::test]
    async fn build_llm_tool_list_filter_matching_nothing_yields_empty_list() {
        let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let state = make_state_with_parts(empty_mock_provider(), Arc::new(registry), Arc::new(mcp));

        let filter = vec!["nonexistent_tool".to_string()];
        let tool_list =
            AcpServer::build_llm_tool_list(&state, Some(&filter), SessionContext::test()).await;
        assert!(tool_list.tools.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn agent_turn_exposes_mcp_tools_to_provider() {
        let (capturing, captured) = ToolCapturingProvider::new(vec![text_only_response("done")]);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(capturing));
        let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
        let state = make_state_with_parts(provider, Arc::new(ToolRegistry::new()), Arc::new(mcp));
        let session_id = session_with_user_message(&state, "agent-turn-mcp-tools").await;

        let result = AcpServer::execute_agent_turn(
            &state,
            &session_id,
            &agent_turn_step(json!({})),
            &no_globals(),
            None,
        )
        .await;
        assert!(result.is_ok());

        let calls = captured.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let names = calls[0].as_ref().expect("tools passed to provider");
        assert!(
            names.contains(&"contexts__status".to_string()),
            "mcp tool exposed in workflow step: {:?}",
            names
        );
    }

    #[tokio::test]
    async fn agent_turn_step_tools_filter_covers_mcp_tools() {
        let (capturing, captured) = ToolCapturingProvider::new(vec![text_only_response("done")]);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(capturing));
        let mcp = RecordingMcpClient::new(vec![
            mcp_tool_info("contexts__status"),
            mcp_tool_info("files__read"),
        ]);
        let state = make_state_with_parts(provider, Arc::new(ToolRegistry::new()), Arc::new(mcp));
        let session_id = session_with_user_message(&state, "agent-turn-mcp-filter").await;

        let step = agent_turn_step(json!({ "tools": ["contexts__status"] }));
        let result =
            AcpServer::execute_agent_turn(&state, &session_id, &step, &no_globals(), None).await;
        assert!(result.is_ok());

        let calls = captured.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let names = calls[0].as_ref().expect("tools passed to provider");
        assert!(
            names.contains(&"contexts__status".to_string()),
            "filtered-in MCP tool present: {:?}",
            names
        );
        assert!(
            !names.contains(&"files__read".to_string()),
            "filtered-out MCP tool absent: {:?}",
            names
        );
    }

    #[tokio::test]
    async fn agent_turn_filter_matching_nothing_passes_no_tools() {
        let (capturing, captured) = ToolCapturingProvider::new(vec![text_only_response("done")]);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(capturing));
        let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let state = make_state_with_parts(provider, Arc::new(registry), Arc::new(mcp));
        let session_id = session_with_user_message(&state, "agent-turn-empty-filter").await;

        let step = agent_turn_step(json!({ "tools": ["nonexistent_tool"] }));
        let result =
            AcpServer::execute_agent_turn(&state, &session_id, &step, &no_globals(), None).await;
        assert!(result.is_ok());

        let calls = captured.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].is_none(), "empty filtered list must become None: {:?}", calls[0]);
    }

    #[tokio::test]
    async fn agent_turn_executes_mcp_tool_calls_via_manager() {
        let tool_call = ToolCall {
            name: "contexts__status".to_string(),
            arguments: json!({}),
            id: Some("call-1".to_string()),
        };
        let responses = vec![
            GenerateResponse {
                text: String::new(),
                tool_calls: vec![tool_call],
                is_finished: false,
                ..Default::default()
            },
            text_only_response("final"),
        ];
        let (capturing, _captured) = ToolCapturingProvider::new(responses);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(capturing));
        let (mcp, executed) =
            ExecutingMcpClient::new(vec![mcp_tool_info("contexts__status")], json!({"ok": true}));
        let state = make_state_with_parts(provider, Arc::new(ToolRegistry::new()), Arc::new(mcp));
        let session_id = session_with_user_message(&state, "agent-turn-mcp-exec").await;

        let result = AcpServer::execute_agent_turn(
            &state,
            &session_id,
            &agent_turn_step(json!({})),
            &no_globals(),
            None,
        )
        .await
        .unwrap();
        assert!(result.success);
        assert_eq!(result.text, "final");

        let executed = executed.lock().unwrap();
        assert_eq!(executed.len(), 1, "MCP tool routed to the client manager");
        assert_eq!(executed[0].0, "contexts__status");
        assert_eq!(executed[0].1, json!({}));
    }

    /// Main turn loop: when the provider returns an MCP tool call with no
    /// pre-executed inline result, the loop must route execution through the
    /// MCP client manager instead of failing with "Tool not found".
    #[tokio::test]
    async fn main_loop_executes_mcp_tool_calls_via_manager() {
        let tool_call = ToolCall {
            name: "contexts__status".to_string(),
            arguments: json!({}),
            id: Some("call-1".to_string()),
        };
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(GenerateResponse {
            text: String::new(),
            tool_calls: vec![tool_call],
            is_finished: false,
            ..Default::default()
        }));
        q.push_back(Ok(text_only_response("final")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };
        let (mcp, executed) =
            ExecutingMcpClient::new(vec![mcp_tool_info("contexts__status")], json!({"ok": true}));
        let state = make_state_with_parts(
            Arc::new(Mutex::new(provider)),
            Arc::new(ToolRegistry::new()),
            Arc::new(mcp),
        );
        let session_id = session_with_user_message(&state, "main-loop-mcp-exec").await;

        let out = AcpServer::run_tool_calling_loop(state, &session_id, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(out, "final");

        let executed = executed.lock().unwrap();
        assert_eq!(executed.len(), 1, "MCP tool routed to the client manager");
        assert_eq!(executed[0].0, "contexts__status");
        assert_eq!(executed[0].1, json!({}));
    }

    /// Ask mode: MCP tools carry no registry permissions, so they must not
    /// trigger a permission prompt — they execute via the client manager.
    #[tokio::test]
    async fn main_loop_ask_mode_executes_mcp_tool_without_prompting() {
        let tool_call = ToolCall {
            name: "contexts__status".to_string(),
            arguments: json!({}),
            id: Some("call-1".to_string()),
        };
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(GenerateResponse {
            text: String::new(),
            tool_calls: vec![tool_call],
            is_finished: false,
            ..Default::default()
        }));
        q.push_back(Ok(text_only_response("final")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };
        let (mcp, executed) =
            ExecutingMcpClient::new(vec![mcp_tool_info("contexts__status")], json!({"ok": true}));
        let mut state = make_state_with_parts(
            Arc::new(Mutex::new(provider)),
            Arc::new(ToolRegistry::new()),
            Arc::new(mcp),
        );
        state.permissions.mode = crate::config::PermissionMode::Ask;
        let session_id = session_with_user_message(&state, "main-loop-mcp-ask").await;

        let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompter = ScriptedPrompter {
            decision: drift_tools::PromptDecision::AllowOnce,
            asks: asks.clone(),
        };
        let out = AcpServer::run_tool_calling_loop(
            state,
            &session_id,
            None,
            None,
            Some(std::sync::Arc::new(prompter)),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out, "final");

        let executed = executed.lock().unwrap();
        assert_eq!(executed.len(), 1, "MCP tool executed via the client manager");
        assert_eq!(executed[0].0, "contexts__status");
        assert_eq!(
            asks.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "MCP tools have no registry permissions and must not prompt"
        );
    }

    /// Ask-aware execution path: an MCP tool passed with `Some(&ask)` resolves
    /// zero required permissions, prompts nothing, and runs via the manager.
    #[tokio::test]
    async fn ask_execution_path_runs_mcp_tool_via_manager_without_prompting() {
        let registry: std::sync::Arc<ToolRegistry> = std::sync::Arc::new(ToolRegistry::new());
        let base = drift_core::permissions::PermissionSet::new();
        let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompter = ScriptedPrompter {
            decision: drift_tools::PromptDecision::AllowOnce,
            asks: asks.clone(),
        };
        let overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
            drift_tools::SessionPermissionOverlay::default(),
        ));
        let ask = AskResolution { base: &base, prompter: &prompter, overlay, plan_mode: false };

        let (mcp, executed) =
            ExecutingMcpClient::new(vec![mcp_tool_info("contexts__status")], json!({"ok": true}));
        let mcp: std::sync::Arc<dyn McpClientProvider + Send + Sync> = std::sync::Arc::new(mcp);
        let calls = vec![ToolCall {
            name: "contexts__status".to_string(),
            arguments: json!({}),
            id: Some("c1".to_string()),
        }];
        let r = AcpServer::execute_tool_calls_with_mcp(
            &registry,
            &mcp,
            &calls,
            Some(&ask),
            false,
            None,
            SessionContext::test(),
            Duration::from_secs(1),
            None,
        )
        .await;
        assert!(!r[0].is_error, "MCP call must succeed: {:?}", r[0].content);
        assert_eq!(r[0].content, json!({"ok": true}));
        assert_eq!(executed.lock().unwrap().len(), 1);
        assert_eq!(
            asks.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "no permission prompt for MCP tools"
        );
    }

    // ========================================================================
    // Client-side tool tests (capability gating + routing)
    // ========================================================================

    use agent_client_protocol::schema::v1::FileSystemCapabilities;

    fn caps(read: bool, write: bool, terminal: bool) -> ClientCapabilities {
        ClientCapabilities::new()
            .fs(FileSystemCapabilities::new().read_text_file(read).write_text_file(write))
            .terminal(terminal)
    }

    fn planned_names(
        caps_val: Option<&ClientCapabilities>,
        ext: &[drift_tools::ClientExtTool],
        registry: &ToolRegistry,
        filter: Option<&[String]>,
    ) -> Vec<String> {
        AcpServer::plan_client_tools(caps_val, ext, registry, filter)
            .into_iter()
            .map(|t| t.tool_name)
            .collect()
    }

    #[test]
    fn client_tools_absent_without_capabilities() {
        let registry = ToolRegistry::new();
        assert!(planned_names(None, &[], &registry, None).is_empty());
        let none = caps(false, false, false);
        assert!(planned_names(Some(&none), &[], &registry, None).is_empty());
    }

    #[test]
    fn client_tools_gated_per_capability() {
        let registry = ToolRegistry::new();

        let read_only = caps(true, false, false);
        let names = planned_names(Some(&read_only), &[], &registry, None);
        assert_eq!(names, vec!["fs_read_text_file"]);

        let write_only = caps(false, true, false);
        let names = planned_names(Some(&write_only), &[], &registry, None);
        assert_eq!(names, vec!["fs_write_text_file"]);

        let terminal_only = caps(false, false, true);
        let names = planned_names(Some(&terminal_only), &[], &registry, None);
        assert_eq!(
            names,
            vec![
                "terminal_create",
                "terminal_output",
                "terminal_wait_for_exit",
                "terminal_kill",
                "terminal_release"
            ]
        );

        let all = caps(true, true, true);
        assert_eq!(planned_names(Some(&all), &[], &registry, None).len(), 7);
    }

    #[test]
    fn client_ext_tools_included_and_wire_method_is_the_name() {
        let registry = ToolRegistry::new();
        let ext = vec![drift_tools::ClientExtTool {
            name: "_screenshot".to_string(),
            description: "take a screenshot".to_string(),
            input_schema: serde_json::json!({"type": "object", "properties": {}}),
        }];
        let planned =
            AcpServer::plan_client_tools(Some(&caps(false, false, false)), &ext, &registry, None);
        assert_eq!(planned.len(), 1);
        assert_eq!(planned[0].tool_name, "_screenshot");
        assert_eq!(planned[0].wire_method, "_screenshot");
        assert!(planned[0].description.contains("client-side"));
    }

    #[test]
    fn client_tools_shadowed_by_registry_names_are_dropped() {
        // Built-in registry tools always win a name collision: a client
        // tool with the same name must not be advertised at all.
        let mut registry = ToolRegistry::new();
        registry.register("fs_read_text_file", MockTool);
        let all = caps(true, true, false);
        let names = planned_names(Some(&all), &[], &registry, None);
        assert_eq!(names, vec!["fs_write_text_file"], "shadowed name dropped: {names:?}");
    }

    #[test]
    fn client_tools_respect_the_step_filter() {
        let registry = ToolRegistry::new();
        let all = caps(true, true, true);
        let filter = vec!["fs_read_text_file".to_string()];
        let names = planned_names(Some(&all), &[], &registry, Some(&filter));
        assert_eq!(names, vec!["fs_read_text_file"]);
    }

    #[test]
    fn client_tool_wire_method_maps_catalog_and_ext_names_only() {
        assert_eq!(
            AcpServer::client_tool_wire_method("fs_read_text_file").as_deref(),
            Some("fs/read_text_file")
        );
        assert_eq!(
            AcpServer::client_tool_wire_method("terminal_wait_for_exit").as_deref(),
            Some("terminal/wait_for_exit")
        );
        assert_eq!(
            AcpServer::client_tool_wire_method("_custom_tool").as_deref(),
            Some("_custom_tool")
        );
        assert_eq!(AcpServer::client_tool_wire_method("file_read"), None);
        assert_eq!(AcpServer::client_tool_wire_method("srv__tool"), None);
    }

    /// A mock invoker recording invocations, standing in for a live client.
    struct MockClientInvoker {
        calls: std::sync::Mutex<Vec<(String, Value)>>,
        reply: Result<Value, String>,
    }

    impl drift_tools::ClientToolInvoker for MockClientInvoker {
        fn invoke(
            &self,
            wire_method: &str,
            params: Value,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Value, String>> + Send + '_>>
        {
            self.calls.lock().unwrap().push((wire_method.to_string(), params));
            let reply = self.reply.clone();
            Box::pin(async move { reply })
        }
    }

    #[tokio::test]
    async fn client_tool_call_routes_to_the_invoker_on_registry_miss() {
        let registry = Arc::new(ToolRegistry::new());
        let invoker = Arc::new(MockClientInvoker {
            calls: std::sync::Mutex::new(Vec::new()),
            reply: Ok(json!({"content": "file text from client"})),
        });
        let calls = vec![ToolCall {
            name: "fs_read_text_file".to_string(),
            arguments: json!({"path": "/w/main.rs"}),
            id: Some("c1".to_string()),
        }];
        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            None,
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            Some(invoker.clone() as Arc<dyn drift_tools::ClientToolInvoker>),
        )
        .await;

        assert_eq!(results.len(), 1);
        assert!(!results[0].is_error, "client call must succeed: {:?}", results[0]);
        assert_eq!(results[0].content, json!({"content": "file text from client"}));
        let recorded = invoker.calls.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, "fs/read_text_file", "tool name mapped to wire method");
        assert_eq!(recorded[0].1["path"], "/w/main.rs");
    }

    #[tokio::test]
    async fn client_tool_error_reply_becomes_an_error_result() {
        let registry = Arc::new(ToolRegistry::new());
        let invoker = Arc::new(MockClientInvoker {
            calls: std::sync::Mutex::new(Vec::new()),
            reply: Err("client rejected fs/write_text_file: permission denied".to_string()),
        });
        let calls = vec![ToolCall {
            name: "fs_write_text_file".to_string(),
            arguments: json!({"path": "/w/out.txt", "content": "hi"}),
            id: Some("c2".to_string()),
        }];
        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            None,
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            Some(invoker as Arc<dyn drift_tools::ClientToolInvoker>),
        )
        .await;
        assert!(results[0].is_error);
        assert!(
            results[0].content["error"].as_str().unwrap().contains("permission denied"),
            "client's error must reach the model: {:?}",
            results[0]
        );
    }

    #[tokio::test]
    async fn client_tool_name_without_invoker_still_fails_as_not_found() {
        // No live connection (chat mode / tests): a client-tool name must
        // fall through to the normal not-found path, not panic or hang.
        let registry = Arc::new(ToolRegistry::new());
        let calls = vec![ToolCall {
            name: "fs_read_text_file".to_string(),
            arguments: json!({"path": "/w/main.rs"}),
            id: Some("c3".to_string()),
        }];
        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            None,
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            None,
        )
        .await;
        assert!(results[0].is_error);
        assert!(
            results[0].content["error"].as_str().unwrap().contains("Tool not found"),
            "got: {:?}",
            results[0]
        );
    }

    #[tokio::test]
    async fn registry_tool_shadows_a_client_tool_name_in_routing() {
        // Even with an invoker present, a registry hit must win: the
        // built-in executes and the invoker is never consulted.
        let mut registry = ToolRegistry::new();
        registry.register("fs_read_text_file", MockTool);
        let registry = Arc::new(registry);
        let invoker = Arc::new(MockClientInvoker {
            calls: std::sync::Mutex::new(Vec::new()),
            reply: Ok(json!({"from": "client"})),
        });
        let calls = vec![ToolCall {
            name: "fs_read_text_file".to_string(),
            arguments: json!({}),
            id: Some("c4".to_string()),
        }];
        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            None,
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            Some(invoker.clone() as Arc<dyn drift_tools::ClientToolInvoker>),
        )
        .await;
        assert!(!results[0].is_error);
        assert!(invoker.calls.lock().unwrap().is_empty(), "invoker must not be consulted");
    }

    // ========================================================================
    // Tool result spill tests
    // ========================================================================

    struct BigOutputTool;

    impl DriftTool for BigOutputTool {
        fn name(&self) -> &str {
            "big_output"
        }
        fn description(&self) -> &str {
            "returns a large payload"
        }
        fn execute(
            &self,
            _input: &Value,
            _ctx: &SessionContext,
        ) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(Value::String("x".repeat(20_000)))
        }
    }

    fn big_output_registry() -> Arc<ToolRegistry> {
        let mut registry = ToolRegistry::new();
        registry.register("big_output", BigOutputTool);
        Arc::new(registry)
    }

    fn spill_policy(dir: &std::path::Path, max_inline_bytes: usize) -> ToolResultSpill {
        ToolResultSpill { outputs_dir: dir.to_path_buf(), max_inline_bytes }
    }

    fn big_call(id: Option<&str>) -> drift_provider::ToolCall {
        drift_provider::ToolCall {
            name: "big_output".to_string(),
            arguments: json!({}),
            id: id.map(String::from),
        }
    }

    #[tokio::test]
    async fn spill_truncates_oversized_tool_result() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let spill = spill_policy(&outputs, 16 * 1024);
        let results = AcpServer::execute_tool_calls_inner(
            &big_output_registry(),
            None,
            &[big_call(Some("call-1"))],
            None,
            false,
            Some(&spill),
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            None,
        )
        .await;

        assert_eq!(results.len(), 1);
        let r = &results[0];
        assert!(!r.is_error);
        assert_eq!(r.name, "big_output");
        assert_eq!(r.id, Some("call-1".to_string()));
        // `"` + 20,000 x's + `"` = 20,002 serialized bytes.
        let text = r.content.as_str().expect("spilled content is pointer text");
        assert!(text.contains("Tool output too large: 20,002 bytes"), "got: {text}");
        let saved = outputs.join("call_call-1.log");
        assert!(text.contains(&saved.display().to_string()), "got: {text}");
        assert!(text.contains("file_read"), "pointer tells the agent how to read it back");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "x".repeat(20_000));
    }

    #[test]
    fn spill_excludes_media_from_the_size_check_and_preserves_it() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        // A budget the non-media JSON fits comfortably under, but the huge
        // `data` payload (if counted) would blow through by three orders of
        // magnitude -- proving `media` is excluded from the size check.
        let spill = spill_policy(&outputs, 256);
        let huge_media_data = "A".repeat(50_000);
        let result = ToolResult {
            name: "media_read".to_string(),
            content: json!({
                "path": "photo.png",
                "bytes": 50_000,
                "media": [{ "data": huge_media_data.clone(), "mime_type": "image/png" }],
            }),
            is_error: false,
            id: Some("call-media".to_string()),
        };

        let spilled = spill.apply(result);

        // The measured (non-media) JSON is small, so nothing should spill
        // at all: the original content survives untouched, media included.
        assert_eq!(spilled.content["path"], "photo.png");
        assert_eq!(spilled.content["media"][0]["data"], huge_media_data);
        assert!(!outputs.exists(), "nothing should have spilled to disk");
    }

    #[test]
    fn spill_still_spills_the_text_half_when_media_is_present_and_text_is_huge() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let spill = spill_policy(&outputs, 64);
        let media_data = "B".repeat(200);
        let result = ToolResult {
            name: "media_read".to_string(),
            content: json!({
                "huge_unrelated_field": "x".repeat(10_000),
                "media": [{ "data": media_data.clone(), "mime_type": "image/png" }],
            }),
            is_error: false,
            id: Some("call-media-2".to_string()),
        };

        let spilled = spill.apply(result);

        // Text half spilled to a pointer note, but media survives inline.
        assert_eq!(spilled.content["media"][0]["data"], media_data, "media must not be spilled");
        let note = spilled.content["note"].as_str().expect("spilled note text");
        assert!(note.contains("Tool output too large"), "got: {note}");
        assert!(
            outputs.join("call_call-media-2.log").exists(),
            "the oversized non-media text must still spill to disk"
        );
    }

    #[tokio::test]
    async fn spill_passes_through_small_tool_result() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let registry = Arc::new(registry);
        let calls = vec![drift_provider::ToolCall {
            name: "mock_tool".to_string(),
            arguments: json!({ "test": "value" }),
            id: Some("c".to_string()),
        }];
        let spill = spill_policy(&outputs, 16 * 1024);
        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            Some(&spill),
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            None,
        )
        .await;

        assert_eq!(
            results[0].content,
            json!({ "result": "success", "input": { "test": "value" } })
        );
        assert!(!outputs.exists(), "nothing spilled for an under-budget result");
    }

    #[tokio::test]
    async fn spill_respects_custom_threshold() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let registry = Arc::new(registry);
        let calls = vec![drift_provider::ToolCall {
            name: "mock_tool".to_string(),
            arguments: json!({}),
            id: Some("c".to_string()),
        }];
        let spill = spill_policy(&outputs, 10);
        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            Some(&spill),
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            None,
        )
        .await;

        let text = results[0].content.as_str().expect("spilled at the 10-byte budget");
        assert!(text.contains("Tool output too large"), "got: {text}");
        // Object content spills as pretty JSON.
        let saved = std::fs::read_to_string(outputs.join("call_c.log")).unwrap();
        assert_eq!(
            saved,
            serde_json::to_string_pretty(&json!({ "result": "success", "input": {} })).unwrap()
        );
    }

    #[tokio::test]
    async fn spill_keeps_original_content_when_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        std::fs::create_dir_all(&outputs).unwrap();
        // Read-only directory: the spill write fails and the original content
        // must survive inline rather than being lost.
        let mut perms = std::fs::metadata(&outputs).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&outputs, perms).unwrap();

        let spill = spill_policy(&outputs, 16 * 1024);
        let results = AcpServer::execute_tool_calls_inner(
            &big_output_registry(),
            None,
            &[big_call(Some("call-1"))],
            None,
            false,
            Some(&spill),
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            None,
        )
        .await;

        // Restore writability before asserting so tempdir cleanup can't fail.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&outputs, perms).unwrap();
        }
        #[cfg(not(unix))]
        {
            let mut perms = std::fs::metadata(&outputs).unwrap().permissions();
            perms.set_readonly(false);
            std::fs::set_permissions(&outputs, perms).unwrap();
        }

        assert_eq!(results[0].content, Value::String("x".repeat(20_000)));
    }

    #[tokio::test]
    async fn spill_truncates_mcp_tool_result() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let (mcp, _executed) = ExecutingMcpClient::new(
            vec![mcp_tool_info("srv__big")],
            Value::String("y".repeat(20_000)),
        );
        let mcp: Arc<dyn McpClientProvider + Send + Sync> = Arc::new(mcp);
        let registry = Arc::new(ToolRegistry::new());
        let calls = vec![ToolCall {
            name: "srv__big".to_string(),
            arguments: json!({}),
            id: Some("m1".to_string()),
        }];
        let spill = spill_policy(&outputs, 16 * 1024);
        let r = AcpServer::execute_tool_calls_with_mcp(
            &registry,
            &mcp,
            &calls,
            None,
            false,
            Some(&spill),
            SessionContext::test(),
            Duration::from_secs(1),
            None,
        )
        .await;

        let text = r[0].content.as_str().expect("MCP result spilled");
        assert!(text.contains("Tool output too large: 20,002 bytes"), "got: {text}");
        assert_eq!(
            std::fs::read_to_string(outputs.join("call_m1.log")).unwrap(),
            "y".repeat(20_000)
        );
    }

    #[tokio::test]
    async fn spill_idless_calls_produce_unique_files() {
        let dir = tempfile::tempdir().unwrap();
        let outputs = dir.path().join("outputs");
        let spill = spill_policy(&outputs, 16 * 1024);
        let results = AcpServer::execute_tool_calls_inner(
            &big_output_registry(),
            None,
            &[big_call(None), big_call(None)],
            None,
            false,
            Some(&spill),
            SessionContext::test(),
            None,
            Duration::from_secs(1),
            None,
        )
        .await;

        assert_eq!(results.len(), 2);
        for r in &results {
            assert!(r.content.as_str().unwrap().contains("Tool output too large"));
        }
        let mut files: Vec<_> = std::fs::read_dir(&outputs)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        files.sort();
        assert_eq!(files.len(), 2, "each id-less call spilled to its own file");
        assert_ne!(files[0], files[1]);
        for f in &files {
            assert!(f.starts_with("call_seq_"), "unexpected spill file name: {f}");
            assert_eq!(std::fs::read_to_string(outputs.join(f)).unwrap(), "x".repeat(20_000));
        }
    }

    // ========================================================================
    // Hooks Wiring Tests (PreToolUse / PostToolUse)
    // ========================================================================

    fn hooks_config_for(
        event: &str,
        matcher: Option<&str>,
        command: &str,
    ) -> drift_tools::hooks_config::HooksConfig {
        let mut hooks = HashMap::new();
        hooks.insert(
            event.to_string(),
            vec![drift_tools::hooks_config::MatcherGroup {
                matcher: matcher.map(str::to_string),
                hooks: vec![drift_tools::hooks_config::HookHandler {
                    command: command.to_string(),
                    timeout: None,
                }],
            }],
        );
        drift_tools::hooks_config::HooksConfig { hooks }
    }

    #[tokio::test]
    async fn pre_tool_use_deny_blocks_execution_without_running_the_tool() {
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let registry = Arc::new(registry);
        let calls = vec![drift_provider::ToolCall {
            name: "mock_tool".to_string(),
            arguments: json!({ "test": "value" }),
            id: Some("c1".to_string()),
        }];
        // exit 2 -> blocking deny; stderr becomes the reason surfaced to the model.
        let hooks = hooks_config_for(
            "PreToolUse",
            Some("mock_tool"),
            "cat >/dev/null; echo 'no mock tools allowed' 1>&2; exit 2",
        );

        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            None,
            SessionContext::test(),
            Some(&hooks),
            Duration::from_secs(1),
            None,
        )
        .await;

        assert_eq!(results.len(), 1);
        assert!(results[0].is_error);
        let msg = results[0].content.to_string();
        assert!(msg.contains("no mock tools allowed"), "got: {msg}");
        assert!(msg.contains("blocked by a pre-tool-use hook"), "got: {msg}");
    }

    #[tokio::test]
    async fn pre_tool_use_non_matching_matcher_does_not_block() {
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let registry = Arc::new(registry);
        let calls = vec![drift_provider::ToolCall {
            name: "mock_tool".to_string(),
            arguments: json!({ "test": "value" }),
            id: Some("c1".to_string()),
        }];
        // Matcher only fires for a different tool name -> mock_tool runs normally.
        let hooks = hooks_config_for("PreToolUse", Some("other_tool"), "cat >/dev/null; exit 2");

        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            None,
            SessionContext::test(),
            Some(&hooks),
            Duration::from_secs(1),
            None,
        )
        .await;

        assert_eq!(results.len(), 1);
        assert!(!results[0].is_error);
        assert_eq!(
            results[0].content,
            json!({ "result": "success", "input": { "test": "value" } })
        );
    }

    #[tokio::test]
    async fn pre_tool_use_updated_input_replaces_arguments_before_execution() {
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let registry = Arc::new(registry);
        let calls = vec![drift_provider::ToolCall {
            name: "mock_tool".to_string(),
            arguments: json!({ "test": "original" }),
            id: Some("c1".to_string()),
        }];
        let hooks = hooks_config_for(
            "PreToolUse",
            Some("mock_tool"),
            r#"cat >/dev/null; echo '{"updated_input": {"test": "patched"}}'"#,
        );

        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            None,
            SessionContext::test(),
            Some(&hooks),
            Duration::from_secs(1),
            None,
        )
        .await;

        assert_eq!(results.len(), 1);
        assert!(!results[0].is_error);
        assert_eq!(
            results[0].content,
            json!({ "result": "success", "input": { "test": "patched" } }),
            "MockTool must have executed against the hook's updated_input, not the original"
        );
    }

    #[tokio::test]
    async fn post_tool_use_additional_context_is_appended_to_result_content() {
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let registry = Arc::new(registry);
        let calls = vec![drift_provider::ToolCall {
            name: "mock_tool".to_string(),
            arguments: json!({ "test": "value" }),
            id: Some("c1".to_string()),
        }];
        let hooks = hooks_config_for(
            "PostToolUse",
            Some("mock_tool"),
            r#"cat >/dev/null; echo '{"additional_context": "remember to double-check X"}'"#,
        );

        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            None,
            SessionContext::test(),
            Some(&hooks),
            Duration::from_secs(1),
            None,
        )
        .await;

        assert_eq!(results.len(), 1);
        assert!(!results[0].is_error);
        let obj = results[0].content.as_object().expect("object content with hook_context");
        assert_eq!(
            obj.get("result").unwrap(),
            &json!({ "result": "success", "input": { "test": "value" } })
        );
        assert_eq!(obj.get("hook_context").unwrap(), "remember to double-check X");
    }

    #[tokio::test]
    async fn post_tool_use_hook_does_not_run_for_a_denied_call() {
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let registry = Arc::new(registry);
        let calls = vec![drift_provider::ToolCall {
            name: "mock_tool".to_string(),
            arguments: json!({ "test": "value" }),
            id: Some("c1".to_string()),
        }];
        let mut hooks_map = HashMap::new();
        hooks_map.insert(
            "PreToolUse".to_string(),
            vec![drift_tools::hooks_config::MatcherGroup {
                matcher: Some("mock_tool".to_string()),
                hooks: vec![drift_tools::hooks_config::HookHandler {
                    command: "cat >/dev/null; exit 2".to_string(),
                    timeout: None,
                }],
            }],
        );
        hooks_map.insert(
            "PostToolUse".to_string(),
            vec![drift_tools::hooks_config::MatcherGroup {
                matcher: Some("mock_tool".to_string()),
                hooks: vec![drift_tools::hooks_config::HookHandler {
                    command:
                        r#"cat >/dev/null; echo '{"additional_context": "should never appear"}'"#
                            .to_string(),
                    timeout: None,
                }],
            }],
        );
        let hooks = drift_tools::hooks_config::HooksConfig { hooks: hooks_map };

        let results = AcpServer::execute_tool_calls_inner(
            &registry,
            None,
            &calls,
            None,
            false,
            None,
            SessionContext::test(),
            Some(&hooks),
            Duration::from_secs(1),
            None,
        )
        .await;

        assert_eq!(results.len(), 1);
        assert!(results[0].is_error, "PreToolUse deny must still block execution");
        let msg = results[0].content.to_string();
        assert!(
            !msg.contains("should never appear"),
            "PostToolUse hook must not run for a call PreToolUse already denied: {msg}"
        );
    }

    // ========================================================================
    // Lifecycle hook tests (SessionStart/SessionEnd/UserPromptSubmit/Stop,
    // PreCompact/PostCompact)
    // ========================================================================

    #[tokio::test]
    async fn user_prompt_submit_hook_deny_blocks_the_prompt() {
        // exit 2 -> blocking deny; stderr is the reason.
        let hooks = hooks_config_for(
            "UserPromptSubmit",
            None,
            "cat >/dev/null; echo 'not allowed here' >&2; exit 2",
        );
        let sid = DriftSessionId("upsh-deny".to_string());
        let cwd = std::env::current_dir().unwrap();
        let result = run_user_prompt_submit_hook(&hooks, &sid, &cwd, "do something").await;
        let reason = result.expect_err("deny must block the prompt");
        assert!(reason.contains("not allowed here"), "hook's reason surfaces: {reason}");
    }

    #[tokio::test]
    async fn user_prompt_submit_hook_appends_additional_context() {
        let hooks = hooks_config_for(
            "UserPromptSubmit",
            None,
            r#"cat >/dev/null; echo '{"additional_context": "on branch main"}'"#,
        );
        let sid = DriftSessionId("upsh-ctx".to_string());
        let cwd = std::env::current_dir().unwrap();
        let result = run_user_prompt_submit_hook(&hooks, &sid, &cwd, "do something").await.unwrap();
        assert!(result.starts_with("do something"), "original prompt kept: {result}");
        assert!(result.contains("on branch main"), "hook context appended: {result}");
    }

    #[tokio::test]
    async fn user_prompt_submit_hook_passthrough_when_unconfigured() {
        let hooks = drift_tools::hooks_config::HooksConfig::default();
        let sid = DriftSessionId("upsh-pass".to_string());
        let cwd = std::env::current_dir().unwrap();
        let result = run_user_prompt_submit_hook(&hooks, &sid, &cwd, "hello").await.unwrap();
        assert_eq!(result, "hello", "no hooks -> prompt unchanged");
    }

    #[tokio::test]
    async fn stop_hook_deny_reason_continues_the_turn() {
        let hooks = hooks_config_for(
            "Stop",
            None,
            "cat >/dev/null; echo 'plan item 3 still open' >&2; exit 2",
        );
        let sid = DriftSessionId("stop-continue".to_string());
        let reason = run_stop_hook(&hooks, &sid).await;
        assert_eq!(reason.as_deref(), Some("plan item 3 still open"));
    }

    #[tokio::test]
    async fn stop_hook_none_lets_the_turn_end() {
        let hooks = hooks_config_for("Stop", None, "cat >/dev/null; exit 0");
        let sid = DriftSessionId("stop-end".to_string());
        assert_eq!(run_stop_hook(&hooks, &sid).await, None);
        // Unconfigured behaves the same.
        let empty = drift_tools::hooks_config::HooksConfig::default();
        assert_eq!(run_stop_hook(&empty, &sid).await, None);
    }

    #[tokio::test]
    async fn session_start_and_end_hooks_receive_the_lifecycle_payload() {
        // Both hooks write their stdin (the event payload) to a file; assert
        // the common fields and the per-event extras arrive as documented.
        let dir = tempfile::tempdir().unwrap();
        let start_out = dir.path().join("start.json");
        let end_out = dir.path().join("end.json");
        let start_hooks =
            hooks_config_for("SessionStart", None, &format!("cat > {}", start_out.display()));
        let end_hooks =
            hooks_config_for("SessionEnd", None, &format!("cat > {}", end_out.display()));
        let sid = DriftSessionId("lifecycle-payload".to_string());

        run_session_start_hook(&start_hooks, &sid, "new").await;
        let start_payload: Value =
            serde_json::from_str(&std::fs::read_to_string(&start_out).unwrap()).unwrap();
        assert_eq!(start_payload["hook_event_name"], "SessionStart");
        assert_eq!(start_payload["session_id"], "lifecycle-payload");
        assert_eq!(start_payload["source"], "new");
        assert!(start_payload["cwd"].is_string());

        run_session_end_hook(&end_hooks, &sid, "close").await;
        let end_payload: Value =
            serde_json::from_str(&std::fs::read_to_string(&end_out).unwrap()).unwrap();
        assert_eq!(end_payload["hook_event_name"], "SessionEnd");
        assert_eq!(end_payload["reason"], "close");
    }

    #[tokio::test]
    async fn pre_and_post_compact_hooks_fire_around_compaction() {
        // A provider whose only reply is the summary text used by compact_once.
        let provider = MockProvider::new(vec![text_only_response("summary of earlier messages")]);
        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id.clone();
        for i in 0..6 {
            session_manager
                .add_message(&sid, Message::User(format!("message {i}").into()))
                .await
                .unwrap();
            session_manager
                .add_message(&sid, Message::Assistant(format!("reply {i}").into()))
                .await
                .unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let pre_out = dir.path().join("pre.json");
        let post_out = dir.path().join("post.json");
        let mut hooks_map = HashMap::new();
        hooks_map.insert(
            "PreCompact".to_string(),
            vec![drift_tools::hooks_config::MatcherGroup {
                matcher: None,
                hooks: vec![drift_tools::hooks_config::HookHandler {
                    command: format!("cat > {}", pre_out.display()),
                    timeout: None,
                }],
            }],
        );
        hooks_map.insert(
            "PostCompact".to_string(),
            vec![drift_tools::hooks_config::MatcherGroup {
                matcher: None,
                hooks: vec![drift_tools::hooks_config::HookHandler {
                    command: format!("cat > {}", post_out.display()),
                    timeout: None,
                }],
            }],
        );

        let state = ServerState {
            provider: Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: drift_tools::hooks_config::HooksConfig { hooks: hooks_map },
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let summarized = AcpServer::compact_once(&state, &sid, 2, &None).await.unwrap();
        assert!(summarized > 0, "compaction must actually summarize");

        let pre: Value = serde_json::from_str(&std::fs::read_to_string(&pre_out).unwrap()).unwrap();
        assert_eq!(pre["hook_event_name"], "PreCompact");
        assert_eq!(pre["summarize_count"].as_u64().unwrap() as usize, summarized);
        assert!(pre["message_count"].as_u64().unwrap() >= 12);

        let post: Value =
            serde_json::from_str(&std::fs::read_to_string(&post_out).unwrap()).unwrap();
        assert_eq!(post["hook_event_name"], "PostCompact");
        assert_eq!(post["summarized_count"].as_u64().unwrap() as usize, summarized);
        assert!(
            post["message_count"].as_u64().unwrap() < 12 + 1,
            "post-compaction count reflects the shrunk history: {post}"
        );
    }

    #[tokio::test]
    async fn execute_acp_session_exposes_mcp_tools_to_provider() {
        let (capturing, captured) = ToolCapturingProvider::new(vec![text_only_response("done")]);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(capturing));
        let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
        let state = make_state_with_parts(provider, Arc::new(ToolRegistry::new()), Arc::new(mcp));
        let session_id = DriftSessionId("parent-mcp-tools".to_string());

        let step = drift_core::workflow::Step {
            id: "acp_step".to_string(),
            step_type: StepType::AcpSession,
            config: json!({ "prompt": "Hello" }),
            transitions: vec![],
        };

        let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
        assert!(result.is_ok());
        assert!(result.unwrap().success);

        let calls = captured.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let names = calls[0].as_ref().expect("tools passed to provider");
        assert!(
            names.contains(&"contexts__status".to_string()),
            "mcp tool exposed in sub-session step: {:?}",
            names
        );
    }

    #[tokio::test]
    async fn initialize_meta_tool_names_includes_connected_mcp_tools() {
        let mcp = RecordingMcpClient::new(vec![mcp_tool_info("contexts__status")]);
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let state = make_state_with_parts(empty_mock_provider(), Arc::new(registry), Arc::new(mcp));

        let names = AcpServer::initialize_meta_tool_names(&state).await;
        assert!(names.contains(&"mock_tool".to_string()), "registry tool: {:?}", names);
        assert!(
            names.contains(&"contexts__status".to_string()),
            "mcp tool in initialize _meta: {:?}",
            names
        );
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "names sorted");
    }

    #[test]
    fn advertised_config_options_meta_documents_the_system_prompt_config_id() {
        let meta = AcpServer::advertised_config_options_meta();
        let entries = meta.as_array().expect("configOptions must be a JSON array");
        let system_prompt =
            entries.iter().find(|e| e["id"] == AcpServer::SYSTEM_PROMPT_CONFIG_ID).expect(
                "the system_prompt config id must be advertised in initialize's _meta.configOptions",
            );
        assert_eq!(system_prompt["type"], "string");
        let description = system_prompt["description"].as_str().unwrap();
        assert!(description.contains("set_config_option"));
        assert!(
            description.contains("empty") && description.contains("default"),
            "the advertised description must document the blank-value revert-to-default \
             behavior, so a client can discover it without reading drift's source: {description}"
        );
    }

    // ========================================================================
    // session/set_mode broadcast (SessionModeState) tests
    // ========================================================================

    #[tokio::test]
    async fn build_session_mode_state_lists_all_five_modes_and_reports_the_default() {
        let mut state = make_timeout_server_state();
        state.permissions = crate::acp_permission::PermissionRuntime::new(
            crate::config::PermissionMode::Enforce,
            drift_core::permissions::PermissionSet::new(),
        );

        let mode_state = AcpServer::build_session_mode_state(&state, "sess-modes-1").await;
        assert_eq!(mode_state.current_mode_id.0.as_ref(), "enforce");
        assert_eq!(mode_state.available_modes.len(), 5, "all five modes must be advertised");
        let ids: Vec<&str> = mode_state.available_modes.iter().map(|m| m.id.0.as_ref()).collect();
        for expected in ["enforce", "ask", "bypass", "plan", "auto_approve"] {
            assert!(ids.contains(&expected), "{expected} missing from advertised modes: {ids:?}");
        }
        // Every advertised mode must carry a non-empty description so a
        // client rendering a mode picker has something to show.
        for mode in &mode_state.available_modes {
            assert!(
                mode.description.as_deref().is_some_and(|d| !d.is_empty()),
                "mode {} must have a description",
                mode.id.0
            );
        }
    }

    #[tokio::test]
    async fn build_session_mode_state_reports_a_session_specific_override() {
        let mut state = make_timeout_server_state();
        state.permissions = crate::acp_permission::PermissionRuntime::new(
            crate::config::PermissionMode::Enforce,
            drift_core::permissions::PermissionSet::new(),
        );
        state
            .permissions
            .set_mode_override("sess-modes-2", crate::config::PermissionMode::Plan)
            .await;

        let mode_state = AcpServer::build_session_mode_state(&state, "sess-modes-2").await;
        assert_eq!(
            mode_state.current_mode_id.0.as_ref(),
            "plan",
            "current_mode_id must reflect the session's override, not the server default"
        );

        // A different session with no override still reports the default.
        let other = AcpServer::build_session_mode_state(&state, "sess-modes-other").await;
        assert_eq!(other.current_mode_id.0.as_ref(), "enforce");
    }

    #[tokio::test]
    async fn connect_acp_mcp_servers_connects_stdio_and_http_skips_others() {
        use agent_client_protocol::schema::v1::{HttpHeader, McpServerHttp, McpServerStdio};

        let mock = RecordingMcpClient::new(Vec::new());
        let mock = Arc::new(mock);
        let provider: Arc<Mutex<dyn TextGenerator>> =
            Arc::new(Mutex::new(MockProvider::new(vec![])));
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>,
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let stdio = McpServer::Stdio(
            McpServerStdio::new("fs", "/usr/bin/mcp-fs")
                .args(vec!["--root".to_string(), "/tmp".to_string()]),
        );
        let http = McpServer::Http({
            let mut h = McpServerHttp::new("remote", "https://example.com/mcp");
            h.headers = vec![HttpHeader::new("Authorization", "Bearer xyz")];
            h
        });

        AcpServer::connect_acp_mcp_servers(&state, &[stdio, http]).await;

        let stdio_connects = mock.stdio_connects.lock().unwrap();
        assert_eq!(stdio_connects.len(), 1);
        assert_eq!(stdio_connects[0].0, "fs");
        assert_eq!(stdio_connects[0].1, "/usr/bin/mcp-fs");
        assert_eq!(stdio_connects[0].2, vec!["--root".to_string(), "/tmp".to_string()]);

        let http_connects = mock.http_connects.lock().unwrap();
        assert_eq!(http_connects.len(), 1);
        assert_eq!(http_connects[0].0, "remote");
        assert_eq!(http_connects[0].1, "https://example.com/mcp");
        assert_eq!(http_connects[0].2, Some("Bearer xyz".to_string()));
    }

    fn stdio_config(name: &str, command: &str) -> McpServerConfig {
        McpServerConfig {
            name: name.to_string(),
            transport: McpTransport::Stdio,
            command: command.to_string(),
            args: vec![],
            url: None,
            auth_header: None,
            description: None,
            enabled: true,
            env: HashMap::new(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn apply_mcp_reconcile_connects_new_servers() {
        let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
        let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
        let mut watch = McpConfigWatch::default();

        apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;

        assert_eq!(mock.stdio_connects.lock().unwrap().len(), 1);
        assert_eq!(mock.stdio_connects.lock().unwrap()[0].0, "fs");
        assert!(watch.managed.contains_key("fs"));
    }

    #[tokio::test]
    async fn apply_mcp_reconcile_skips_unchanged_and_disconnects_removed() {
        let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
        let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
        let mut watch = McpConfigWatch::default();

        apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
        // Second reconcile with the SAME config must not reconnect.
        apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
        assert_eq!(
            mock.stdio_connects.lock().unwrap().len(),
            1,
            "unchanged server not reconnected"
        );

        // Removing the server from desired set disconnects it.
        apply_mcp_reconcile(&manager, &mut watch, vec![]).await;
        assert_eq!(mock.disconnects.lock().unwrap().clone(), vec!["fs".to_string()]);
        assert!(!watch.managed.contains_key("fs"));
    }

    #[tokio::test]
    async fn apply_mcp_reconcile_reconnects_changed_server() {
        let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
        let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
        let mut watch = McpConfigWatch::default();

        apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
        // Same name, different command → disconnect old, connect new.
        apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs2")]).await;

        assert_eq!(mock.disconnects.lock().unwrap().clone(), vec!["fs".to_string()]);
        let connects = mock.stdio_connects.lock().unwrap();
        assert_eq!(connects.len(), 2);
        assert_eq!(connects[1].1, "/bin/fs2");
    }

    #[tokio::test]
    async fn apply_mcp_reconcile_disconnects_disabled_server() {
        let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
        let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
        let mut watch = McpConfigWatch::default();

        apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
        let mut disabled = stdio_config("fs", "/bin/fs");
        disabled.enabled = false;
        apply_mcp_reconcile(&manager, &mut watch, vec![disabled]).await;

        assert_eq!(mock.disconnects.lock().unwrap().clone(), vec!["fs".to_string()]);
        assert!(!watch.managed.contains_key("fs"));
    }

    #[tokio::test]
    async fn failed_connect_is_queued_and_retried_until_it_connects() {
        // A server that fails to connect must land on the connecting queue
        // (not `managed`) and be picked up by a later retry pass once it
        // becomes available — without any config change.
        let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
        mock.failing.lock().unwrap().insert("fs".to_string());
        let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
        let mut watch = McpConfigWatch::default();

        apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
        assert!(watch.pending.contains_key("fs"), "failed connect must be queued");
        assert!(!watch.managed.contains_key("fs"), "failed connect must not be managed");

        // Retry passes keep failing while the server is unavailable.
        retry_pending_mcp_servers(&manager, &mut watch).await;
        assert!(watch.pending.contains_key("fs"));
        assert!(!watch.managed.contains_key("fs"));

        // The server comes up: the next retry pass connects it and removes
        // it from the queue.
        mock.failing.lock().unwrap().remove("fs");
        retry_pending_mcp_servers(&manager, &mut watch).await;
        assert!(!watch.pending.contains_key("fs"), "connected server must leave the queue");
        assert!(watch.managed.contains_key("fs"));
        assert_eq!(
            mock.stdio_connects.lock().unwrap().len(),
            3,
            "one reconcile attempt + two retry passes"
        );
    }

    #[tokio::test]
    async fn queued_server_is_dropped_when_removed_from_config() {
        let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
        mock.failing.lock().unwrap().insert("fs".to_string());
        let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
        let mut watch = McpConfigWatch::default();

        apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
        assert!(watch.pending.contains_key("fs"));

        // Server removed from config while queued: dropped from the queue,
        // never retried again.
        apply_mcp_reconcile(&manager, &mut watch, vec![]).await;
        assert!(!watch.pending.contains_key("fs"));
        retry_pending_mcp_servers(&manager, &mut watch).await;
        assert_eq!(mock.stdio_connects.lock().unwrap().len(), 1, "no retry after removal");
    }

    #[tokio::test(start_paused = true)]
    async fn hanging_connect_times_out_and_stays_queued() {
        // A connect that never completes must be abandoned after
        // MCP_CONNECT_TIMEOUT and stay on the queue — with paused time the
        // timeout fires immediately, so this asserts the timeout wiring
        // without waiting 5 real seconds.
        let mock = Arc::new(RecordingMcpClient::new(Vec::new()));
        mock.hanging.lock().unwrap().insert("fs".to_string());
        let manager = Arc::clone(&mock) as Arc<dyn McpClientProvider + Send + Sync>;
        let mut watch = McpConfigWatch::default();

        apply_mcp_reconcile(&manager, &mut watch, vec![stdio_config("fs", "/bin/fs")]).await;
        assert!(watch.pending.contains_key("fs"), "timed-out connect must stay queued");
        assert!(!watch.managed.contains_key("fs"));

        // Same for the sequential retry pass: it must complete (not hang)
        // and leave the server queued.
        retry_pending_mcp_servers(&manager, &mut watch).await;
        assert!(watch.pending.contains_key("fs"));
        assert!(!watch.managed.contains_key("fs"));
    }

    #[tokio::test]
    async fn test_mcp_call_success() {
        let mock = MockMcpClientManager::new(Ok(json!({"status": "ok"})));
        let state = make_server_state_with_mcp(mock);

        let step = drift_core::workflow::Step {
            id: "test_step".to_string(),
            step_type: StepType::McpCall,
            config: json!({
                "tool_name": "server__tool",
                "arguments": {"key": "value"}
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_mcp_call(&state, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.data["status"], "ok");
        assert_eq!(output.step_id, "test_step");
    }

    #[tokio::test]
    async fn test_mcp_call_missing_tool_name() {
        let mock = MockMcpClientManager::new(Ok(Value::Null));
        let state = make_server_state_with_mcp(mock);

        let step = drift_core::workflow::Step {
            id: "test_step".to_string(),
            step_type: StepType::McpCall,
            config: json!({}),
            transitions: vec![],
        };

        let result = AcpServer::execute_mcp_call(&state, &step).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            AcpServerError::InvalidRequest(msg) => {
                assert!(msg.contains("tool_name"));
            }
            e => panic!("expected InvalidRequest, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_mcp_call_invalid_format() {
        let mock = MockMcpClientManager::new(Err(drift_tools::McpError::ToolNotFound(
            "Invalid tool name format: 'invalid'. Expected 'server_name__tool_name'".into(),
        )));
        let state = make_server_state_with_mcp(mock);

        let step = drift_core::workflow::Step {
            id: "test_step".to_string(),
            step_type: StepType::McpCall,
            config: json!({
                "tool_name": "invalid",
                "arguments": {}
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_mcp_call(&state, &step).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            AcpServerError::ToolError(msg) => {
                assert!(msg.contains("MCP call failed"));
            }
            e => panic!("expected ToolError, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_mcp_call_mock_error() {
        let mock = MockMcpClientManager::new(Err(drift_tools::McpError::ServerNotFound(
            "mock-server".into(),
        )));
        let state = make_server_state_with_mcp(mock);

        let step = drift_core::workflow::Step {
            id: "test_step".to_string(),
            step_type: StepType::McpCall,
            config: json!({
                "tool_name": "mock-server__tool",
                "arguments": {}
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_mcp_call(&state, &step).await;
        assert!(result.is_err());
        match result.unwrap_err() {
            AcpServerError::ToolError(msg) => {
                assert!(msg.contains("MCP call failed"));
                assert!(msg.contains("mock-server"));
            }
            e => panic!("expected ToolError, got {:?}", e),
        }
    }

    #[tokio::test]
    async fn test_mcp_call_with_complex_arguments() {
        let expected_args = json!({
            "nested": {"key": "value"},
            "array": [1, 2, 3],
            "string": "hello"
        });
        let mock = MockMcpClientManager::new(Ok(json!({"result": "ok"})));
        let state = make_server_state_with_mcp(mock);

        let step = drift_core::workflow::Step {
            id: "test_step".to_string(),
            step_type: StepType::McpCall,
            config: json!({
                "tool_name": "server__tool",
                "arguments": expected_args
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_mcp_call(&state, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.data["result"], "ok");
    }

    // ========================================================================
    // ACP Session Step Tests
    // ========================================================================

    struct SlowMockProvider {
        sleep_ms: u64,
    }

    #[async_trait]
    impl TextGenerator for SlowMockProvider {
        async fn generate_text(
            &mut self,
            _messages: Messages,
        ) -> drift_provider::DriftProviderResult<GenerateResponse> {
            tokio::time::sleep(Duration::from_millis(self.sleep_ms)).await;
            Ok(GenerateResponse {
                text: "slow response".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            })
        }

        async fn generate_text_with_tools(
            &mut self,
            _messages: Messages,
            _tools: Option<ToolList>,
        ) -> drift_provider::DriftProviderResult<GenerateResponse> {
            tokio::time::sleep(Duration::from_millis(self.sleep_ms)).await;
            Ok(GenerateResponse {
                text: "slow response with tools".to_string(),
                tool_calls: vec![],
                is_finished: true,
                ..Default::default()
            })
        }
    }

    #[tokio::test]
    async fn test_execute_acp_session_success() {
        let responses = vec![GenerateResponse {
            text: "Task completed successfully.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("parent-session".to_string());

        let step = drift_core::workflow::Step {
            id: "acp_step".to_string(),
            step_type: StepType::AcpSession,
            config: json!({
                "prompt": "What is 2 + 2?",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.step_id, "acp_step");
        assert!(output.success);
        assert_eq!(output.text, "Task completed successfully.");
    }

    #[tokio::test]
    async fn test_execute_acp_session_cleans_up_sub_session() {
        let responses = vec![GenerateResponse {
            text: "done".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("parent-cleanup".to_string());
        let step = drift_core::workflow::Step {
            id: "acp_cleanup".to_string(),
            step_type: StepType::AcpSession,
            config: json!({ "prompt": "hi" }),
            transitions: vec![],
        };

        let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
        assert!(result.is_ok());

        let sessions = state.session_manager.list_sessions().await;
        let leaked: Vec<String> =
            sessions.iter().map(|s| s.id.0.clone()).filter(|id| id.starts_with("sub-")).collect();
        assert!(leaked.is_empty(), "sub-session leaked: {:?}", leaked);
    }

    #[tokio::test]
    async fn test_execute_script_step_runs_inline_script() {
        let mock = MockProvider::new(vec![]);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let step = drift_core::workflow::Step {
            id: "script_step".to_string(),
            step_type: StepType::Script,
            config: json!({ "source": "let x = 1 + 2;" }),
            transitions: vec![],
        };

        let result = AcpServer::execute_script(&state, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.step_id, "script_step");
        assert!(output.success, "script should run: {}", output.text);
        assert_eq!(output.data["executed"], true);
    }

    #[tokio::test]
    async fn test_execute_acp_session_provider_error() {
        let responses = vec![];
        let mock = MockProvider::new(responses);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("parent-session-error".to_string());

        let step = drift_core::workflow::Step {
            id: "acp_step_error".to_string(),
            step_type: StepType::AcpSession,
            config: json!({
                "prompt": "This will fail",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.step_id, "acp_step_error");
        assert!(!output.success);
        assert!(output.text.contains("Provider error"));
    }

    #[tokio::test]
    async fn test_execute_acp_session_timeout() {
        let slow_mock = SlowMockProvider { sleep_ms: 2000 };
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(slow_mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("parent-session-timeout".to_string());

        let step = drift_core::workflow::Step {
            id: "acp_step_timeout".to_string(),
            step_type: StepType::AcpSession,
            config: json!({
                "prompt": "This will timeout",
                "timeout_seconds": 1,
            }),
            transitions: vec![],
        };

        let start = std::time::Instant::now();
        let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
        let elapsed = start.elapsed();

        assert!(result.is_ok());
        let output = result.unwrap();
        assert_eq!(output.step_id, "acp_step_timeout");
        assert!(!output.success);
        assert!(output.text.contains("timed out after 1s"));
        assert!(output.data["timeout"].as_bool().unwrap_or(false));
        assert!(
            elapsed < Duration::from_millis(1500),
            "Timeout should fire in ~1s, took {:?}",
            elapsed
        );
    }

    /// Regression test for a real ACP-mode responsiveness bug: `handle_
    /// prompt_request` used to call `ensure_system_message` unconditionally
    /// on every `session/prompt` -- including one that turns out to be a
    /// slash command like `/delegate`, resolved later in the same handler --
    /// and that function took its own standalone `provider.lock().await`
    /// just to sync tool documentation. Since the default provider is a
    /// single `Arc<Mutex<dyn TextGenerator>>` shared by every session with
    /// no explicit override, and an already-running turn holds that exact
    /// mutex locked for its entire LLM HTTP round-trip (`call_provider`),
    /// this made `ensure_system_message` -- and therefore the whole
    /// `session/prompt` handler, including a slash command that never
    /// touches the provider at all -- block for as long as that unrelated
    /// turn's generation call was in flight.
    ///
    /// Simulated here by holding the provider's own lock (as a real
    /// in-flight generation would) and proving `ensure_system_message`
    /// still resolves immediately rather than waiting on it.
    #[tokio::test]
    async fn ensure_system_message_does_not_block_on_an_in_flight_provider_lock() {
        let provider: Arc<Mutex<dyn TextGenerator>> =
            Arc::new(Mutex::new(MockProvider::new(vec![])));
        let state = make_state_with_parts(
            provider.clone(),
            Arc::new(ToolRegistry::new()),
            Arc::new(McpClientManager::new()),
        );
        let session_id = DriftSessionId("ensure-system-message-lock-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;

        let _held = provider.lock().await;

        // If `ensure_system_message` incorrectly took its own
        // `provider.lock().await` (the bug this guards against), this would
        // hang until `_held` is dropped -- the timeout turns that hang into
        // a clear test failure instead of the whole suite stalling.
        let call = tokio::time::timeout(
            std::time::Duration::from_millis(500),
            AcpServer::ensure_system_message(&state, &session_id),
        )
        .await;
        assert!(
            call.is_ok(),
            "ensure_system_message must not block on another session's in-flight provider lock"
        );
    }

    #[tokio::test]
    async fn test_execute_acp_session_empty_prompt() {
        let responses = vec![GenerateResponse {
            text: "Default prompt response.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("parent-session-empty".to_string());

        let step = drift_core::workflow::Step {
            id: "acp_step_empty".to_string(),
            step_type: StepType::AcpSession,
            config: json!({
                "prompt": "",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "Default prompt response.");
    }

    #[tokio::test]
    async fn test_execute_acp_session_with_system_prompt() {
        let responses = vec![GenerateResponse {
            text: "System prompt respected.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("parent-session-sys".to_string());

        let step = drift_core::workflow::Step {
            id: "acp_step_sys".to_string(),
            step_type: StepType::AcpSession,
            config: json!({
                "prompt": "Hello",
                "system_prompt": "You are a helpful assistant.",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "System prompt respected.");
    }

    #[tokio::test]
    async fn test_execute_acp_session_default_timeout() {
        let responses = vec![GenerateResponse {
            text: "Fast response".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("parent-session-default-timeout".to_string());

        let step = drift_core::workflow::Step {
            id: "acp_step_default_timeout".to_string(),
            step_type: StepType::AcpSession,
            config: json!({
                "prompt": "Hello",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "Fast response");
    }

    #[tokio::test]
    async fn test_execute_acp_session_with_tools() {
        let responses = vec![GenerateResponse {
            text: "Used tools successfully.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

        let mut tool_registry = ToolRegistry::new();
        tool_registry.register("mock_tool", MockTool);

        let state = ServerState {
            provider,
            tool_registry: Arc::new(tool_registry),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("parent-session-tools".to_string());

        let step = drift_core::workflow::Step {
            id: "acp_step_tools".to_string(),
            step_type: StepType::AcpSession,
            config: json!({
                "prompt": "Use the mock tool",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "Used tools successfully.");
    }

    #[tokio::test]
    async fn test_execute_acp_session_whitespace_prompt() {
        let responses = vec![GenerateResponse {
            text: "Handled whitespace prompt.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = MockProvider::new(responses);
        let provider: Arc<Mutex<dyn TextGenerator>> = Arc::new(Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("parent-session-whitespace".to_string());

        let step = drift_core::workflow::Step {
            id: "acp_step_whitespace".to_string(),
            step_type: StepType::AcpSession,
            config: json!({
                "prompt": "   \n\t  ",
            }),
            transitions: vec![],
        };

        let result = AcpServer::execute_acp_session(&state, &session_id, &step).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output.success);
        assert_eq!(output.text, "Handled whitespace prompt.");
    }

    // ========================================================================
    // Pre-restore Session Tests (--session CLI flag)
    // ========================================================================

    #[tokio::test]
    async fn test_pre_restore_session_no_create_when_not_on_disk() {
        let state = ServerState {
            provider: Arc::new(Mutex::new(MockProvider::new(vec![]))),
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: Some("preload-test-session".to_string()),
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: "PRELOAD-AGENT-PROMPT".to_string(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        // Verify session does NOT exist before pre-restore
        let sid = DriftSessionId("preload-test-session".to_string());
        assert!(!state.session_manager.session_exists(&sid).await);

        AcpServer::pre_restore_session(&state).await;

        // Session must NOT be created — `--session` is resume-only now.
        assert!(!state.session_manager.session_exists(&sid).await);
    }

    #[tokio::test]
    async fn test_pre_restore_session_none_is_noop() {
        let state = ServerState {
            provider: Arc::new(Mutex::new(MockProvider::new(vec![]))),
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        // Should not panic or create any sessions
        AcpServer::pre_restore_session(&state).await;
    }

    #[tokio::test]
    async fn test_pre_restore_session_skips_when_already_in_memory() {
        let state = ServerState {
            provider: Arc::new(Mutex::new(MockProvider::new(vec![]))),
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: Some("already-loaded".to_string()),
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        // Create session in memory first
        let sid = DriftSessionId("already-loaded".to_string());
        state
            .session_manager
            .create_session_with_id("already-loaded", "Existing".to_string())
            .await;
        assert!(state.session_manager.session_exists(&sid).await);

        // Pre-restore should see session exists and skip
        AcpServer::pre_restore_session(&state).await;

        // Should still exist with exactly the messages we added (no extra system message)
        assert!(state.session_manager.session_exists(&sid).await);
    }

    // ========================================================================
    // session/load semantics — must NOT create a blank session for unknown IDs
    // ========================================================================

    #[tokio::test]
    async fn test_session_loadable_false_for_unknown_id_and_does_not_create() {
        let state = ServerState {
            provider: Arc::new(Mutex::new(MockProvider::new(vec![]))),
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let sid = DriftSessionId("never-created".to_string());
        assert!(!state.session_manager.session_exists(&sid).await);

        // Unknown ID is not loadable...
        assert!(!AcpServer::session_loadable(&state, "never-created").await);

        // ...and the check must not have created a blank session as a side effect.
        assert!(!state.session_manager.session_exists(&sid).await);
    }

    #[tokio::test]
    async fn test_session_loadable_true_for_in_memory_session() {
        let state = ServerState {
            provider: Arc::new(Mutex::new(MockProvider::new(vec![]))),
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        state.session_manager.create_session_with_id("live-session", "Existing".to_string()).await;

        assert!(AcpServer::session_loadable(&state, "live-session").await);
    }

    #[test]
    fn test_acp_server_stores_preload_session_id() {
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let registry = ToolRegistry::new();
        let mcp_manager = McpClientManager::new();
        let session_manager = make_session_manager();

        let server = AcpServer::new(
            config,
            registry,
            mcp_manager,
            session_manager,
            None,
            Some("my-session".to_string()),
            false,
            CompactionConfig::default(),
            PermissionRuntime::default(),
            String::new(),
            None,
            MemoryBinding::empty(),
            crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            Default::default(),
            Duration::from_secs(30),
            std::sync::Arc::new(crate::config::DriftConfig::default()),
        )
        .unwrap();
        assert_eq!(server.state().preload_session_id, Some("my-session".to_string()));
    }

    #[test]
    fn test_acp_server_preload_session_id_none_by_default() {
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let registry = ToolRegistry::new();
        let mcp_manager = McpClientManager::new();
        let session_manager = make_session_manager();

        let server = AcpServer::new(
            config,
            registry,
            mcp_manager,
            session_manager,
            None,
            None,
            false,
            CompactionConfig::default(),
            PermissionRuntime::default(),
            String::new(),
            None,
            MemoryBinding::empty(),
            crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            Default::default(),
            Duration::from_secs(30),
            std::sync::Arc::new(crate::config::DriftConfig::default()),
        )
        .unwrap();
        assert_eq!(server.state().preload_session_id, None);
    }

    #[tokio::test]
    async fn loop_uses_captured_tool_results_without_reexecuting() {
        use drift_provider::{GenerateResponse, ToolCall, ToolResult};
        use std::sync::atomic::{AtomicUsize, Ordering};

        // A counter tool — proves the loop must NOT re-execute when
        // results are already present in response.tool_results.
        struct CounterTool {
            counter: Arc<AtomicUsize>,
        }

        impl DriftTool for CounterTool {
            fn name(&self) -> &str {
                "noop"
            }

            fn description(&self) -> &str {
                "Counts executions"
            }

            fn execute(
                &self,
                _input: &Value,
                _ctx: &SessionContext,
            ) -> Result<Value, Box<dyn std::error::Error + Send + Sync>> {
                self.counter.fetch_add(1, Ordering::SeqCst);
                Ok(serde_json::json!({ "ok": true }))
            }
        }

        let counter = Arc::new(AtomicUsize::new(0));
        let mut registry = ToolRegistry::new();
        registry.register("noop", CounterTool { counter: counter.clone() });

        let first = GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: "noop".into(),
                arguments: serde_json::json!({}),
                id: Some("c1".into()),
            }],
            tool_results: vec![ToolResult {
                name: "noop".into(),
                content: serde_json::json!({ "ok": true }),
                is_error: false,
                id: Some("c1".into()),
            }],
            is_finished: false,
            reasoning_content: None,
            usage: None,
            model_used: None,
        };
        let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };

        let mock = MockProvider::new(vec![first, final_resp]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let state = ServerState {
            provider,
            tool_registry: Arc::new(registry),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let session_id = DriftSessionId("capture-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("run noop".into()))
            .await
            .unwrap();

        let out = AcpServer::run_tool_calling_loop(state, &session_id, None, None, None, None)
            .await
            .expect("loop ok");

        assert_eq!(out, "done");
        assert_eq!(
            counter.load(Ordering::SeqCst),
            0,
            "tool registry must not be invoked when results are pre-captured"
        );
    }

    #[tokio::test]
    async fn loop_accumulates_token_usage_into_session() {
        use drift_provider::{GenerateResponse, TokenUsage, ToolCall, ToolResult};

        // `first` carries usage and a pre-captured tool result — the loop
        // forwards the tool result without re-executing, then calls the
        // provider a second time to get `final_resp`.
        let first = GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: "noop".into(),
                arguments: serde_json::json!({}),
                id: Some("u1".into()),
            }],
            tool_results: vec![ToolResult {
                name: "noop".into(),
                content: serde_json::json!({ "ok": true }),
                is_error: false,
                id: Some("u1".into()),
            }],
            is_finished: false,
            usage: Some(TokenUsage {
                input_tokens: 100,
                output_tokens: 20,
                cache_read_tokens: 5,
                cache_creation_tokens: 3,
            }),
            model_used: None,
            reasoning_content: None,
        };
        let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };

        let mock = MockProvider::new(vec![first, final_resp]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        let session_id = DriftSessionId("usage-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;
        state.session_manager.add_message(&session_id, Message::User("hi".into())).await.unwrap();

        let out =
            AcpServer::run_tool_calling_loop(state.clone(), &session_id, None, None, None, None)
                .await
                .unwrap();
        assert_eq!(out, "done");

        // Only `first` had usage — `final_resp` had none — so totals come
        // solely from `first`: total = cache_read(5) + cache_creation(3) + output(20) = 28.
        let s = state.session_manager.get_session(&session_id).await.unwrap();
        assert_eq!(s.token_usage.total_tokens, 28);
        assert_eq!(s.token_usage.cache_hit_tokens, 5);
    }

    #[tokio::test]
    async fn cancel_token_signals_pending_waiter() {
        let token = CancelToken::default();
        assert!(!token.is_cancelled());

        let waiter = {
            let token = token.clone();
            tokio::spawn(async move {
                token.cancelled().await;
            })
        };

        // Give the waiter a chance to register, then cancel.
        tokio::task::yield_now().await;
        token.cancel();

        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("cancelled() must resolve after cancel()")
            .expect("waiter task joins cleanly");
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn cancel_token_resolves_when_already_cancelled() {
        let token = CancelToken::default();
        token.cancel();
        // Must return immediately even though cancel happened before the await.
        tokio::time::timeout(Duration::from_millis(200), token.cancelled())
            .await
            .expect("cancelled() resolves when flag already set");
    }

    #[tokio::test]
    async fn handle_cancel_cancels_registered_token() {
        let mock = MockProvider::new(vec![]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let token = CancelToken::default();
        state.cancellations.lock().await.insert("sess-cancel".to_string(), token.clone());

        AcpServer::handle_cancel(
            state.clone(),
            CancelNotification::new(SessionId::new("sess-cancel")),
        )
        .await;
        assert!(token.is_cancelled(), "registered token must be cancelled");

        // Cancelling an unknown session is a harmless no-op.
        AcpServer::handle_cancel(state, CancelNotification::new(SessionId::new("missing"))).await;
    }

    /// A cancelled turn must end cleanly: the `tokio::select!` both
    /// `handle_prompt_request` and chat mode race the turn against resolves to
    /// "cancelled", and no partial assistant message is recorded. Exercises
    /// the same select pattern with a provider whose response never arrives.
    #[tokio::test]
    async fn cancelled_turn_exits_without_partial_assistant_message() {
        struct NeverProvider;

        #[async_trait]
        impl TextGenerator for NeverProvider {
            async fn generate_text(
                &mut self,
                _messages: Messages,
            ) -> DriftProviderResult<GenerateResponse> {
                std::future::pending().await
            }
            async fn generate_text_with_tools(
                &mut self,
                _messages: Messages,
                _tools: Option<ToolList>,
            ) -> DriftProviderResult<GenerateResponse> {
                std::future::pending().await
            }
        }

        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(NeverProvider));
        let session_manager = make_session_manager();
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        let session_id = DriftSessionId("cancel-mid-turn".to_string());
        session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;
        session_manager.add_message(&session_id, Message::User("hi".into())).await.unwrap();

        let cancel_token = CancelToken::default();
        state.cancellations.lock().await.insert(session_id.0.clone(), cancel_token.clone());

        // Cancel from another task once the turn is in flight, as `/cancel`
        // (via the registry) or a client `session/cancel` would.
        let canceller = {
            let t = cancel_token.clone();
            tokio::spawn(async move { t.cancel() })
        };

        let turn =
            AcpServer::run_tool_calling_loop(state.clone(), &session_id, None, None, None, None);
        let result = tokio::select! {
            biased;
            _ = cancel_token.cancelled() => None,
            r = turn => Some(r),
        };
        canceller.await.unwrap();

        assert!(result.is_none(), "cancellation must win the race against the turn");
        let messages = session_manager.get_messages(&session_id).await.unwrap();
        assert!(
            !messages.iter().any(|m| matches!(m, Message::Assistant(_))),
            "a cancelled turn must not record a partial assistant message"
        );
    }

    #[tokio::test]
    async fn loop_emits_tool_call_and_update_notifications() {
        use drift_provider::{GenerateResponse, ToolCall, ToolResult};

        // `first` carries a pre-captured tool result so the loop forwards it
        // without touching the registry, then calls the provider again to get
        // `final_resp`.
        let first = GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: "file_read".into(),
                arguments: json!({ "path": "/tmp/x" }),
                id: Some("call-1".into()),
            }],
            tool_results: vec![ToolResult {
                name: "file_read".into(),
                content: json!("file contents"),
                is_error: false,
                id: Some("call-1".into()),
            }],
            is_finished: false,
            usage: None,
            reasoning_content: None,
            model_used: None,
        };
        let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };

        let mock = MockProvider::new(vec![first, final_resp]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        let session_id = DriftSessionId("toolcall-notif-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("read it".into()))
            .await
            .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
        let out = AcpServer::run_tool_calling_loop(
            state.clone(),
            &session_id,
            None,
            Some(tx),
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(out, "done");

        let mut started: Option<AcpToolCall> = None;
        let mut completed: Option<ToolCallUpdate> = None;
        while let Ok(n) = rx.try_recv() {
            match n.update {
                SessionUpdate::ToolCall(tc) => started = Some(tc),
                SessionUpdate::ToolCallUpdate(u) => completed = Some(u),
                _ => {}
            }
        }

        let started = started.expect("a tool_call notification must be emitted");
        assert_eq!(started.tool_call_id.0.as_ref(), "call-1");
        assert_eq!(started.status, ToolCallStatus::InProgress);
        assert_eq!(started.kind, AcpToolKind::Read);
        assert_eq!(started.raw_input, Some(json!({ "path": "/tmp/x" })));
        let started_meta = started.meta.expect("tool_call meta must be attached");
        assert_eq!(started_meta["toolName"], "file_read");

        let completed = completed.expect("a tool_call_update notification must be emitted");
        assert_eq!(completed.tool_call_id.0.as_ref(), "call-1");
        assert_eq!(completed.fields.status, Some(ToolCallStatus::Completed));
        assert_eq!(completed.fields.raw_output, Some(json!("file contents")));
        let completed_meta = completed.meta.expect("tool_call_update meta must be attached");
        assert_eq!(completed_meta["toolName"], "file_read");
    }

    #[tokio::test]
    async fn usage_update_reports_context_window_as_size() {
        use drift_provider::TokenUsage;

        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 128_000,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        let session_id = DriftSessionId("usage-size-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;

        let usage = TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
        AcpServer::send_usage_update(&state, &session_id, &usage, None, &Some(tx)).await;

        let notification = rx.try_recv().expect("a usage update must be emitted");
        match notification.update {
            SessionUpdate::UsageUpdate(u) => {
                assert_eq!(u.size, 128_000, "size must equal the configured context window");
                assert_eq!(
                    u.used,
                    usage.context_total(),
                    "used must equal context total (input + cache_read)"
                );
                let meta = u.meta.expect("meta must be attached");
                assert_eq!(meta["sizeHuman"], "128K", "sizeHuman is the formatted window");
                assert_eq!(
                    meta["usedHuman"], "120",
                    "usedHuman = input(100) + cache_read(0) + output(20)"
                );
                assert_eq!(meta["inputHuman"], "100", "inputHuman is the formatted input");
                assert_eq!(meta["outputHuman"], "20", "outputHuman is the formatted output");
                assert_eq!(meta["turnTotalHuman"], "20", "turnTotalHuman matches the total");
            }
            other => panic!("expected a UsageUpdate, got {other:?}"),
        }
    }

    #[test]
    fn format_token_count_scales_to_k_and_m() {
        assert_eq!(format_token_count(0), "0");
        assert_eq!(format_token_count(512), "512");
        assert_eq!(format_token_count(999), "999");
        assert_eq!(format_token_count(1_000), "1K");
        assert_eq!(format_token_count(1_200), "1.2K");
        assert_eq!(format_token_count(128_000), "128K");
        assert_eq!(format_token_count(999_999), "999.9K");
        assert_eq!(format_token_count(1_000_000), "1M");
        assert_eq!(format_token_count(1_500_000), "1.5M");
        assert_eq!(format_token_count(12_340_000), "12.3M");
    }

    #[tokio::test]
    async fn usage_update_size_is_zero_when_context_window_unset() {
        use drift_provider::TokenUsage;

        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        let session_id = DriftSessionId("usage-size-unset-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;

        let usage = TokenUsage {
            input_tokens: 10,
            output_tokens: 2,
            cache_read_tokens: 0,
            cache_creation_tokens: 0,
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
        AcpServer::send_usage_update(&state, &session_id, &usage, None, &Some(tx)).await;

        let notification = rx.try_recv().expect("a usage update must be emitted");
        match notification.update {
            SessionUpdate::UsageUpdate(u) => {
                assert_eq!(u.size, 0, "size stays 0 when context window is unknown");
            }
            other => panic!("expected a UsageUpdate, got {other:?}"),
        }
    }

    // ========================================================================
    // Ask-mode permission resolution tests
    // ========================================================================

    // A prompter that returns a fixed decision and counts invocations.
    struct ScriptedPrompter {
        decision: drift_tools::PromptDecision,
        asks: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    }
    #[async_trait::async_trait]
    impl drift_tools::PermissionPrompter for ScriptedPrompter {
        async fn ask(
            &self,
            _call: &drift_tools::PromptedCall,
            _perm: &drift_core::permissions::Permission,
        ) -> drift_tools::PromptDecision {
            self.asks.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.decision.clone()
        }
    }

    // Minimal permissioned tool: requires fs:read:<path> from the "path" field.
    struct AskFsReadTool;
    impl drift_tools::Tool for AskFsReadTool {
        fn name(&self) -> &str {
            "file_read"
        }
        fn description(&self) -> &str {
            "reads a path"
        }
        fn required_permissions(
            &self,
            input: &serde_json::Value,
            ctx: &SessionContext,
        ) -> Vec<drift_core::permissions::Permission> {
            drift_tools::fs_read_perm_for_test(input, "path", ctx)
        }
        fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &SessionContext,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            Ok(serde_json::json!("file-contents"))
        }
    }

    fn ask_registry() -> std::sync::Arc<ToolRegistry> {
        let mut registry = ToolRegistry::new();
        registry.register("file_read", AskFsReadTool);
        // Strict base: empty allow -> every fs:read:<path> is a gap (Ask).
        registry.set_permissions(drift_core::permissions::PermissionSet::new());
        std::sync::Arc::new(registry)
    }

    fn read_call() -> drift_provider::ToolCall {
        drift_provider::ToolCall {
            id: Some("c1".into()),
            name: "file_read".into(),
            arguments: serde_json::json!({ "path": "/p/a.rs" }),
        }
    }

    #[tokio::test]
    async fn ask_allow_once_executes_and_does_not_cache() {
        let registry = ask_registry();
        let base = drift_core::permissions::PermissionSet::new();
        let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompter = ScriptedPrompter {
            decision: drift_tools::PromptDecision::AllowOnce,
            asks: asks.clone(),
        };
        let overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
            drift_tools::SessionPermissionOverlay::default(),
        ));
        let ask = AskResolution {
            base: &base,
            prompter: &prompter,
            overlay: overlay.clone(),
            plan_mode: false,
        };

        let calls = vec![read_call()];
        let r1 =
            AcpServer::execute_tool_calls(&registry, &calls, Some(&ask), SessionContext::test())
                .await;
        assert!(!r1[0].is_error);
        assert_eq!(r1[0].content, serde_json::json!("file-contents"));
        // Allow-once is not cached: a second turn asks again.
        let r2 =
            AcpServer::execute_tool_calls(&registry, &calls, Some(&ask), SessionContext::test())
                .await;
        assert!(!r2[0].is_error);
        assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn ask_allow_always_suppresses_reask_for_same_permission() {
        let registry = ask_registry();
        let base = drift_core::permissions::PermissionSet::new();
        let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompter = ScriptedPrompter {
            decision: drift_tools::PromptDecision::AllowAlways,
            asks: asks.clone(),
        };
        let overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
            drift_tools::SessionPermissionOverlay::default(),
        ));
        let ask = AskResolution {
            base: &base,
            prompter: &prompter,
            overlay: overlay.clone(),
            plan_mode: false,
        };

        let calls = vec![read_call()];
        let _ =
            AcpServer::execute_tool_calls(&registry, &calls, Some(&ask), SessionContext::test())
                .await;
        let _ =
            AcpServer::execute_tool_calls(&registry, &calls, Some(&ask), SessionContext::test())
                .await;
        assert_eq!(
            asks.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "same exact perm not re-asked"
        );

        // A different path is a different gap -> asks again.
        let other = drift_provider::ToolCall {
            id: Some("c2".into()),
            name: "file_read".into(),
            arguments: serde_json::json!({ "path": "/p/b.rs" }),
        };
        let _ =
            AcpServer::execute_tool_calls(&registry, &[other], Some(&ask), SessionContext::test())
                .await;
        assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn ask_reject_once_yields_permission_error_without_executing() {
        let registry = ask_registry();
        let base = drift_core::permissions::PermissionSet::new();
        let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompter = ScriptedPrompter {
            decision: drift_tools::PromptDecision::RejectOnce(None),
            asks: asks.clone(),
        };
        let overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
            drift_tools::SessionPermissionOverlay::default(),
        ));
        let ask = AskResolution { base: &base, prompter: &prompter, overlay, plan_mode: false };

        let calls = vec![read_call()];
        let r =
            AcpServer::execute_tool_calls(&registry, &calls, Some(&ask), SessionContext::test())
                .await;
        assert!(r[0].is_error);
        assert!(r[0].content.to_string().contains("permission"));
        assert_eq!(asks.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ask_reject_once_and_reject_always_yield_different_messages() {
        // Reject once: the model should be told this specific call was
        // declined, not that the permission is gone for the rest of the
        // session — a later, different call to the same tool may still work.
        let registry = ask_registry();
        let base = drift_core::permissions::PermissionSet::new();
        let once_prompter = ScriptedPrompter {
            decision: drift_tools::PromptDecision::RejectOnce(Some("not now".to_string())),
            asks: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let once_overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
            drift_tools::SessionPermissionOverlay::default(),
        ));
        let once_ask = AskResolution {
            base: &base,
            prompter: &once_prompter,
            overlay: once_overlay,
            plan_mode: false,
        };
        let once_result = AcpServer::execute_tool_calls(
            &registry,
            &[read_call()],
            Some(&once_ask),
            SessionContext::test(),
        )
        .await;
        let once_msg = once_result[0].content.to_string();
        assert!(once_msg.contains("not now"), "reason must be surfaced: {once_msg}");
        assert!(
            !once_msg.contains("rest of"),
            "a one-off reject must not claim a permanent denial: {once_msg}"
        );
        assert!(
            !once_msg.contains("Do not retry this exact"),
            "a one-off reject must not claim the exact call can never be retried: {once_msg}"
        );

        // Reject always: the model should be told this is permanent for the
        // session, distinct from the once-only wording above.
        let always_prompter = ScriptedPrompter {
            decision: drift_tools::PromptDecision::RejectAlways(Some("never".to_string())),
            asks: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        };
        let always_overlay = std::sync::Arc::new(tokio::sync::Mutex::new(
            drift_tools::SessionPermissionOverlay::default(),
        ));
        let always_ask = AskResolution {
            base: &base,
            prompter: &always_prompter,
            overlay: always_overlay,
            plan_mode: false,
        };
        let always_result = AcpServer::execute_tool_calls(
            &registry,
            &[read_call()],
            Some(&always_ask),
            SessionContext::test(),
        )
        .await;
        let always_msg = always_result[0].content.to_string();
        assert!(always_msg.contains("never"), "reason must be surfaced: {always_msg}");
        assert!(
            always_msg.contains("rest of"),
            "a permanent reject must say so distinctly from a one-off: {always_msg}"
        );
        assert_ne!(once_msg, always_msg, "once vs always must produce distinct messages");
    }

    // ========================================================================
    // schedule_wakeup tests
    // ========================================================================

    #[test]
    fn parse_schedule_wakeup_validates_delay_range() {
        let too_low = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 30.0,
            "reason": "test",
            "prompt": "test"
        }));
        assert!(too_low.is_err(), "delay < 60 should fail");
        assert!(too_low.unwrap_err().contains("between 60 and 86400"));

        let too_high = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 90000.0,
            "reason": "test",
            "prompt": "test"
        }));
        assert!(too_high.is_err(), "delay > 86400 should fail");
        assert!(too_high.unwrap_err().contains("between 60 and 86400"));

        let ok = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 300.0,
            "reason": "test",
            "prompt": "test"
        }));
        assert!(ok.is_ok(), "delay within [60, 86400] should succeed");

        let one_day = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 86400.0,
            "reason": "test",
            "prompt": "test"
        }));
        assert!(one_day.is_ok(), "delay of exactly 86400 (1 day) should succeed");
    }

    #[test]
    fn parse_schedule_wakeup_requires_reason_and_prompt() {
        let missing_reason = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 300.0,
            "prompt": "test"
        }));
        assert!(missing_reason.is_err());
        assert!(missing_reason.unwrap_err().to_lowercase().contains("reason"));

        let missing_prompt = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 300.0,
            "reason": "test"
        }));
        assert!(missing_prompt.is_err());
        assert!(missing_prompt.unwrap_err().to_lowercase().contains("prompt"));

        let empty_prompt = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 300.0,
            "reason": "test",
            "prompt": ""
        }));
        assert!(empty_prompt.is_err(), "empty prompt should be rejected like a missing one");
    }

    #[test]
    fn parse_schedule_wakeup_defaults_recurring_to_false() {
        let wakeup = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 300.0,
            "reason": "test",
            "prompt": "do something"
        }))
        .unwrap();
        assert!(!wakeup.recurring);

        let recurring = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 300.0,
            "reason": "test",
            "prompt": "do something",
            "recurring": true
        }))
        .unwrap();
        assert!(recurring.recurring);
    }

    #[test]
    fn parse_schedule_wakeup_requires_exactly_one_of_delay_or_wakeup_at() {
        let neither = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "reason": "test",
            "prompt": "test"
        }));
        assert!(neither.is_err());
        assert!(neither.unwrap_err().contains("one of delay_seconds or wakeup_at is required"));

        let both = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 300.0,
            "wakeup_at": (chrono::Utc::now() + chrono::Duration::minutes(10)).to_rfc3339(),
            "reason": "test",
            "prompt": "test"
        }));
        assert!(both.is_err());
        assert!(both.unwrap_err().contains("not both"));
    }

    #[test]
    fn parse_schedule_wakeup_accepts_valid_wakeup_at() {
        let target = chrono::Utc::now() + chrono::Duration::minutes(10);
        let parsed = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "wakeup_at": target.to_rfc3339(),
            "reason": "test",
            "prompt": "do something"
        }))
        .expect("valid future wakeup_at must parse");
        // ~10 minutes = 600s; allow slack for test execution time.
        assert!(
            (595.0..=600.0).contains(&parsed.delay_seconds),
            "delay_seconds should be derived from wakeup_at, got {}",
            parsed.delay_seconds
        );
        assert!(matches!(parsed.interval, WakeupInterval::FixedInterval(_)));
    }

    #[test]
    fn parse_schedule_wakeup_rejects_wakeup_at_too_soon_or_in_the_past() {
        let too_soon = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "wakeup_at": (chrono::Utc::now() + chrono::Duration::seconds(10)).to_rfc3339(),
            "reason": "test",
            "prompt": "test"
        }));
        assert!(too_soon.is_err());
        assert!(too_soon.unwrap_err().contains("at least 60 seconds in the future"));

        let in_the_past = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "wakeup_at": (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339(),
            "reason": "test",
            "prompt": "test"
        }));
        assert!(in_the_past.is_err(), "a past timestamp must be rejected");
    }

    #[test]
    fn parse_schedule_wakeup_rejects_malformed_wakeup_at() {
        let bad = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "wakeup_at": "not-a-timestamp",
            "reason": "test",
            "prompt": "test"
        }));
        assert!(bad.is_err());
        assert!(bad.unwrap_err().contains("RFC 3339"));
    }

    #[test]
    fn parse_schedule_wakeup_accepts_wakeup_at_with_no_upper_bound() {
        // delay_seconds caps at 86400 (1 day); wakeup_at must not.
        let far_future = chrono::Utc::now() + chrono::Duration::days(30);
        let parsed = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "wakeup_at": far_future.to_rfc3339(),
            "reason": "test",
            "prompt": "next month reminder"
        }));
        assert!(parsed.is_ok(), "wakeup_at 30 days out must be accepted: {parsed:?}");
    }

    #[test]
    fn rescheduled_delay_wakeup_is_unchanged() {
        let original = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "delay_seconds": 300.0,
            "reason": "test",
            "prompt": "poll",
            "recurring": true
        }))
        .unwrap();
        let next = original.rescheduled();
        assert_eq!(next.delay_seconds, 300.0);
        assert!(matches!(next.interval, WakeupInterval::Delay));
    }

    #[test]
    fn rescheduled_fixed_interval_wakeup_recomputes_from_the_original_gap() {
        // wakeup_at 10 minutes out -> interval is ~600s. Rescheduling (as if
        // called right at fire time) must reproduce ~600s again, not drift.
        let target = chrono::Utc::now() + chrono::Duration::minutes(10);
        let original = AcpServer::parse_schedule_wakeup(&serde_json::json!({
            "wakeup_at": target.to_rfc3339(),
            "reason": "test",
            "prompt": "every 10 minutes",
            "recurring": true
        }))
        .unwrap();
        let next = original.rescheduled();
        assert!(
            (595.0..=600.0).contains(&next.delay_seconds),
            "rescheduled delay should reproduce the original ~600s interval, got {}",
            next.delay_seconds
        );
        assert!(matches!(next.interval, WakeupInterval::FixedInterval(_)));
    }

    // ========================================================================
    // completed_tool_call_update: file diffs on the wire
    // ========================================================================

    fn tool_result(name: &str, is_error: bool) -> ToolResult {
        ToolResult {
            name: name.to_string(),
            content: serde_json::json!({"bytes_written": 3}),
            is_error,
            id: Some("call-7".to_string()),
        }
    }

    fn small_change() -> drift_tools::ChangeReport {
        drift_tools::ChangeReport::Text {
            path: "/p/f.txt".into(),
            old: Some("a".into()),
            new: "abc".into(),
        }
    }

    #[test]
    fn a_completed_call_with_a_change_puts_the_diff_first_then_the_text() {
        let u =
            completed_tool_call_update(&tool_result("file_write", false), Some(&small_change()));
        let content = u.fields.content.expect("content");
        assert_eq!(content.len(), 2);
        assert!(matches!(content[0], ToolCallContent::Diff(_)));
        assert!(matches!(content[1], ToolCallContent::Content(_)));
    }

    #[test]
    fn a_failed_call_never_carries_a_diff_even_if_a_change_was_found() {
        // Nothing was changed by a failed call, so a diff on it would be a lie.
        let u = completed_tool_call_update(&tool_result("file_write", true), Some(&small_change()));
        let content = u.fields.content.expect("content");
        assert_eq!(content.len(), 1);
        assert!(matches!(content[0], ToolCallContent::Content(_)));
        assert!(u.meta.as_ref().is_none_or(|m| !m.contains_key("diff")));
    }

    #[test]
    fn a_failed_call_carries_no_size_note_either() {
        let big = drift_tools::ChangeReport::TooLarge {
            path: "/p/big".into(),
            old_bytes: None,
            new_bytes: 9_999_999,
        };
        let u = completed_tool_call_update(&tool_result("file_write", true), Some(&big));
        assert!(u.meta.as_ref().is_none_or(|m| !m.contains_key("diff")));
    }

    #[test]
    fn without_a_change_the_update_is_exactly_what_it_always_was() {
        let u = completed_tool_call_update(&tool_result("file_read", false), None);
        let content = u.fields.content.expect("content");
        assert_eq!(content.len(), 1);
        let meta = u.meta.expect("meta");
        assert_eq!(meta.len(), 1, "only the existing toolName entry: {meta:?}");
        assert_eq!(meta["toolName"], "file_read");
    }

    #[test]
    fn an_oversized_change_adds_a_size_note_to_meta_and_keeps_toolname() {
        let big = drift_tools::ChangeReport::TooLarge {
            path: "/p/big".into(),
            old_bytes: Some(10),
            new_bytes: 300_000,
        };
        let u = completed_tool_call_update(&tool_result("file_write", false), Some(&big));
        assert_eq!(u.fields.content.expect("content").len(), 1, "no diff block");
        let meta = u.meta.expect("meta");
        assert_eq!(meta["toolName"], "file_write");
        assert_eq!(meta["diff"]["truncated"], true);
        assert_eq!(meta["diff"]["newBytes"], 300_000);
    }

    #[test]
    fn the_models_raw_output_is_never_touched_by_a_change() {
        let r = tool_result("file_write", false);
        let with = completed_tool_call_update(&r, Some(&small_change()));
        let without = completed_tool_call_update(&r, None);
        assert_eq!(with.fields.raw_output, without.fields.raw_output);
        assert_eq!(with.fields.raw_output, Some(r.content.clone()));
    }

    // ========================================================================
    // background_turn_prompters: who a wakeup / follow-up turn may ask
    // ========================================================================

    use crate::config::PermissionMode;

    /// Registers an approver for `session` the way a real connection does, but
    /// without a transport: only the broker's bookkeeping matters here.
    fn attach_test_approver(state: &ServerState, session: &str, owner: Option<&str>) {
        struct Silent;
        #[async_trait::async_trait]
        impl
            drift_approval::Channel<
                agent_client_protocol::schema::v1::RequestPermissionRequest,
                agent_client_protocol::schema::v1::RequestPermissionResponse,
            > for Silent
        {
            async fn ask(
                &self,
                _: &str,
                _: drift_approval::ApprovalId,
                _: agent_client_protocol::schema::v1::RequestPermissionRequest,
            ) -> Option<agent_client_protocol::schema::v1::RequestPermissionResponse> {
                std::future::pending().await
            }
            fn withdraw(
                &self,
                _: &str,
                _: &drift_approval::ApprovalId,
                _: &drift_approval::Withdrawal<
                    agent_client_protocol::schema::v1::RequestPermissionResponse,
                >,
            ) {
            }
        }
        state.connections.approvals().attach(
            session,
            drift_approval::ChannelId::fresh(),
            owner.map(str::to_string),
            std::sync::Arc::new(Silent),
        );
    }

    #[tokio::test]
    async fn an_unattended_ask_mode_turn_gets_no_prompter_so_gaps_deny_at_once() {
        // The behaviour that must not regress: nobody connected means no
        // interactive prompter, NOT one that waits out the reconnect grace
        // period on every permission gap of an unattended turn.
        let state = make_timeout_server_state();
        let (prompter, user) =
            AcpServer::background_turn_prompters(&state, "nobody-home", PermissionMode::Ask);
        assert!(prompter.is_none() && user.is_none());
    }

    #[tokio::test]
    async fn an_attached_owner_gets_both_prompters_in_ask_mode() {
        let state = make_timeout_server_state();
        attach_test_approver(&state, "s1", None);
        let (prompter, user) =
            AcpServer::background_turn_prompters(&state, "s1", PermissionMode::Ask);
        assert!(prompter.is_some() && user.is_some());
    }

    #[tokio::test]
    async fn another_users_connection_alone_does_not_count_as_someone_to_ask() {
        let state = make_timeout_server_state();
        state.connections.approvals().claim("s2", &Some("alice".to_string()));
        attach_test_approver(&state, "s2", Some("mallory"));
        let (prompter, user) =
            AcpServer::background_turn_prompters(&state, "s2", PermissionMode::Ask);
        assert!(
            prompter.is_none() && user.is_none(),
            "a connection that could only ever be refused must not make the turn wait"
        );
    }

    #[tokio::test]
    async fn plan_mode_keeps_its_mutation_block_even_with_nobody_attached() {
        let state = make_timeout_server_state();
        let (prompter, user) =
            AcpServer::background_turn_prompters(&state, "nobody-home", PermissionMode::Plan);
        assert!(prompter.is_some(), "plan mode must still route through its mutation block");
        assert!(user.is_none());
    }

    #[tokio::test]
    async fn modes_that_do_not_prompt_get_no_prompter_even_when_someone_is_attached() {
        let state = make_timeout_server_state();
        attach_test_approver(&state, "s3", None);
        for mode in [PermissionMode::Enforce, PermissionMode::Bypass] {
            let (prompter, user) = AcpServer::background_turn_prompters(&state, "s3", mode);
            assert!(prompter.is_none() && user.is_none(), "{mode:?}");
        }
    }

    #[test]
    fn wakeup_should_prompt_matches_wants_interactive_prompter() {
        // Regression test for the bug where `spawn_scheduled_wakeup` hardcoded
        // `prompter: None`, silently downgrading an interactive permission
        // mode to a deny-every-gap enforce policy for any tool call made
        // during a scheduled-wakeup re-entry. The gating condition must match
        // the foreground `session/prompt` path exactly: prompt in every mode
        // that wants an interactive prompter (`Ask`, `Plan`, `AutoApprove`),
        // never in `Enforce` or `Bypass`.
        use crate::config::PermissionMode;
        assert!(AcpServer::wakeup_should_prompt(PermissionMode::Ask));
        assert!(AcpServer::wakeup_should_prompt(PermissionMode::Plan));
        assert!(AcpServer::wakeup_should_prompt(PermissionMode::AutoApprove));
        assert!(!AcpServer::wakeup_should_prompt(PermissionMode::Enforce));
        assert!(!AcpServer::wakeup_should_prompt(PermissionMode::Bypass));
    }

    #[tokio::test]
    async fn schedule_wakeup_special_tool_returns_scheduled_immediately_without_blocking() {
        // Calling schedule_wakeup must return right away (the wait happens in
        // a detached background task) — the special-tool call itself must not
        // block for anywhere near the configured delay.
        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::SCHEDULE_WAKEUP_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "delay_seconds": 3600.0,
                "reason": "long fallback",
                "prompt": "resume the loop"
            }),
        };
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let start = std::time::Instant::now();
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        let elapsed = start.elapsed();

        assert!(!result.is_error, "scheduling must succeed: {:?}", result.content);
        assert_eq!(result.content["scheduled"], true);
        assert_eq!(result.content["delay_seconds"], 3600.0);
        assert!(
            elapsed < Duration::from_secs(1),
            "execute_special_tool must return immediately, took {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn schedule_wakeup_special_tool_accepts_wakeup_at() {
        // End-to-end through execute_special_tool (not just parse_schedule_wakeup
        // directly): a wakeup_at call must be accepted, scheduled immediately
        // (same as delay_seconds), and its reported delay_seconds derived from
        // the timestamp.
        let target = chrono::Utc::now() + chrono::Duration::minutes(30);
        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::SCHEDULE_WAKEUP_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "wakeup_at": target.to_rfc3339(),
                "reason": "specific time reminder",
                "prompt": "resume the loop"
            }),
        };
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let start = std::time::Instant::now();
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        let elapsed = start.elapsed();

        assert!(!result.is_error, "scheduling via wakeup_at must succeed: {:?}", result.content);
        assert_eq!(result.content["scheduled"], true);
        let reported_delay =
            result.content["delay_seconds"].as_f64().expect("delay_seconds must be a number");
        assert!(
            (1795.0..=1800.0).contains(&reported_delay),
            "delay_seconds should be derived from wakeup_at (~1800s), got {reported_delay}"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "execute_special_tool must return immediately, took {elapsed:?}"
        );
    }

    // ========================================================================
    // ask_user special-tool tests
    // ========================================================================

    /// A [`drift_tools::UserPrompter`] that always answers with a fixed
    /// [`drift_tools::UserAnswer`], for exercising `ask_user`'s result
    /// shape without a live ACP/terminal round-trip.
    struct FixedUserPrompter(drift_tools::UserAnswer);

    #[async_trait]
    impl drift_tools::UserPrompter for FixedUserPrompter {
        async fn ask_question(
            &self,
            _question: &str,
            _options: &[String],
        ) -> Option<drift_tools::UserAnswer> {
            Some(self.0.clone())
        }
    }

    #[tokio::test]
    async fn ask_user_special_tool_includes_extra_free_text_when_present() {
        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::ASK_USER_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "question": "Which model?",
                "options": ["Fast", "Accurate"]
            }),
        };
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let user_prompter: Option<Arc<dyn drift_tools::UserPrompter>> =
            Some(Arc::new(FixedUserPrompter(drift_tools::UserAnswer {
                label: "Accurate".to_string(),
                extra: Some("but keep it under 500ms".to_string()),
            })));

        let result =
            AcpServer::execute_special_tool(&state, &session.id, &user_prompter, &None, None, &tc)
                .await;

        assert!(!result.is_error, "ask_user must succeed: {:?}", result.content);
        assert_eq!(result.content["answer"], "Accurate");
        assert_eq!(result.content["extra"], "but keep it under 500ms");
    }

    #[tokio::test]
    async fn ask_user_special_tool_extra_is_null_when_absent() {
        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::ASK_USER_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "question": "Which model?",
                "options": ["Fast", "Accurate"]
            }),
        };
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let user_prompter: Option<Arc<dyn drift_tools::UserPrompter>> =
            Some(Arc::new(FixedUserPrompter(drift_tools::UserAnswer {
                label: "Fast".to_string(),
                extra: None,
            })));

        let result =
            AcpServer::execute_special_tool(&state, &session.id, &user_prompter, &None, None, &tc)
                .await;

        assert!(!result.is_error, "ask_user must succeed: {:?}", result.content);
        assert_eq!(result.content["answer"], "Fast");
        assert!(result.content["extra"].is_null());
    }

    // ========================================================================
    // session_info_update special-tool tests
    // ========================================================================

    /// Builds a minimal [`ServerState`] backed by a persisted
    /// [`SessionManager`] (unlike most test states here, which use an
    /// in-memory-only manager) so `set_session_title`'s metadata write has
    /// somewhere to actually land, and creates one session in it.
    async fn make_state_with_persisted_session(
        dir: &std::path::Path,
    ) -> (ServerState, drift_core::Session) {
        let session_manager = SessionManager::with_persistence(
            dir.to_path_buf(),
            "session-info-update-test".to_string(),
        );
        let session = session_manager.create_session("ACP Session".to_string()).await;
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        (state, session)
    }

    // ========================================================================
    // Per-session cwd tests (make_session_context)
    // ========================================================================

    #[tokio::test]
    async fn make_session_context_prefers_the_sessions_own_cwd_over_the_process_cwd() {
        // Two sessions in the same resident drift process must each get
        // their OWN cwd in the `SessionContext` their tool calls execute
        // against, not the single process-global `std::env::current_dir()`.
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let session_b = state.session_manager.create_session("Session B".to_string()).await;

        state
            .session_manager
            .set_session_cwd(&session.id, std::path::PathBuf::from("/tmp/project-a"))
            .await
            .unwrap();
        state
            .session_manager
            .set_session_cwd(&session_b.id, std::path::PathBuf::from("/tmp/project-b"))
            .await
            .unwrap();

        let ctx_a = AcpServer::make_session_context(&state, &session.id).await;
        let ctx_b = AcpServer::make_session_context(&state, &session_b.id).await;

        assert_eq!(ctx_a.cwd, std::path::PathBuf::from("/tmp/project-a"));
        assert_eq!(ctx_b.cwd, std::path::PathBuf::from("/tmp/project-b"));
        assert_ne!(ctx_a.cwd, ctx_b.cwd, "each session's tool-call cwd is independent");
    }

    #[tokio::test]
    async fn make_session_context_falls_back_to_process_cwd_when_session_has_none() {
        // A session that never had `set_session_cwd` called (created before
        // this existed, or a workflow/test session) must keep resolving to
        // the process cwd, preserving the pre-existing single-directory
        // behavior exactly.
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let ctx = AcpServer::make_session_context(&state, &session.id).await;

        let expected = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        assert_eq!(ctx.cwd, expected);
    }

    // ========================================================================
    // build_session_metadata_meta tests (session/load, session/resume _meta)
    // ========================================================================

    #[tokio::test]
    async fn build_session_metadata_meta_reports_cwd_title_and_counts() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;
        state
            .session_manager
            .set_session_cwd(&session.id, std::path::PathBuf::from("/tmp/meta-test-project"))
            .await
            .unwrap();
        state
            .session_manager
            .add_message(&session.id, Message::User("hello".into()))
            .await
            .unwrap();
        state
            .session_manager
            .add_message(&session.id, Message::Assistant("hi there".to_string().into()))
            .await
            .unwrap();

        let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;

        assert_eq!(meta["sessionId"], serde_json::json!(session.id.0));
        assert_eq!(meta["title"], serde_json::json!("ACP Session"));
        assert_eq!(meta["cwd"], serde_json::json!("/tmp/meta-test-project"));
        assert_eq!(meta["messageCount"], serde_json::json!(2));
        assert_eq!(meta["effectiveMode"], serde_json::json!("enforce"));
        assert!(meta["createdAt"].is_string(), "createdAt must be a string timestamp");
        assert!(
            meta["lastUserMessageAt"].is_string(),
            "lastUserMessageAt must be reported when a user message exists"
        );
        assert!(
            meta["lastActivityAt"].is_string(),
            "lastActivityAt must be reported when any message exists"
        );
        assert!(meta["tokenUsage"].is_object(), "tokenUsage must be a serialized object");
    }

    #[test]
    fn mask_api_key_suffix_returns_only_the_last_four_characters() {
        assert_eq!(mask_api_key_suffix(Some("sk-ant-api03-abcd1234")), Some("1234".to_string()));
        assert_eq!(mask_api_key_suffix(Some("abcd")), Some("abcd".to_string()));
    }

    #[test]
    fn mask_api_key_suffix_returns_none_for_missing_empty_or_too_short_keys() {
        assert_eq!(mask_api_key_suffix(None), None);
        assert_eq!(mask_api_key_suffix(Some("")), None);
        assert_eq!(mask_api_key_suffix(Some("abc")), None, "3 chars is too short to mask usefully");
    }

    #[test]
    fn mask_api_key_suffix_never_panics_on_a_multi_byte_boundary() {
        // A key ending in multi-byte UTF-8 characters must not panic when
        // sliced by byte offset -- this is exactly the class of bug a naive
        // `&key[key.len() - 4..]` str-index slice would risk.
        let key = "sk-test-🔑🔑";
        assert!(mask_api_key_suffix(Some(key)).is_some());
    }

    #[tokio::test]
    async fn build_session_metadata_meta_reports_the_active_model_and_masked_key_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;
        *state.model.write().await = "gpt-4o-mini".to_string();
        *state.api_key_suffix.write().await = Some("wxyz".to_string());

        let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;

        assert_eq!(meta["model"], serde_json::json!("gpt-4o-mini"));
        assert_eq!(meta["apiKeySuffix"], serde_json::json!("wxyz"));
    }

    #[tokio::test]
    async fn build_session_metadata_meta_reports_null_api_key_suffix_when_absent() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;

        assert_eq!(
            meta["apiKeySuffix"],
            serde_json::Value::Null,
            "no api key configured must report null, not omit the field entirely"
        );
    }

    /// Regression test: `createdAt` must come from the same persisted
    /// `SessionMetadata` `session/list` reads, not a reconstruction from
    /// `Session.created_at`'s in-memory `u64` (whole-seconds precision) --
    /// the two used to diverge (sub-second precision lost in the
    /// reconstruction), breaking "session/list must match session/load for
    /// the same session".
    #[tokio::test]
    async fn build_session_metadata_meta_created_at_matches_persisted_metadata_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;
        let persisted = state.session_manager.get_persisted_metadata(&session.id).await.unwrap();

        assert_eq!(
            meta["createdAt"],
            serde_json::json!(persisted.created_at),
            "build_session_metadata_meta's createdAt must exactly match the persisted \
             SessionMetadata's created_at, not a lower-precision reconstruction"
        );
    }

    #[tokio::test]
    async fn build_session_metadata_meta_last_user_message_at_ignores_trailing_non_user_messages() {
        // The most recent message overall is the assistant's reply, not the
        // user's -- lastUserMessageAt must still point at the user turn,
        // while lastActivityAt reflects the truly last message (the reply).
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;
        state
            .session_manager
            .add_message(&session.id, Message::User("question".into()))
            .await
            .unwrap();
        state
            .session_manager
            .add_message(&session.id, Message::Assistant("answer".to_string().into()))
            .await
            .unwrap();

        let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;
        let messages = state.session_manager.get_messages(&session.id).await.unwrap();
        let times = state.session_manager.get_session(&session.id).await.unwrap().message_times;

        // The user message is index 0 (created before the assistant reply),
        // so its timestamp must be <= the last message's timestamp, and
        // lastUserMessageAt must not equal the assistant's own timestamp
        // when they differ.
        assert_eq!(messages.len(), 2);
        let user_ts = times[0].to_rfc3339();
        let last_ts = times[1].to_rfc3339();
        assert_eq!(meta["lastUserMessageAt"], serde_json::json!(user_ts));
        assert_eq!(meta["lastActivityAt"], serde_json::json!(last_ts));
    }

    #[tokio::test]
    async fn build_session_metadata_meta_omits_optional_fields_for_an_empty_session() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let meta = AcpServer::build_session_metadata_meta(&state, &session.id.0).await;

        assert_eq!(meta["sessionId"], serde_json::json!(session.id.0));
        assert_eq!(meta["messageCount"], serde_json::json!(0));
        assert!(!meta.contains_key("cwd"), "no cwd was ever set, so it must be omitted entirely");
        assert!(
            !meta.contains_key("lastUserMessageAt"),
            "no user message exists yet, so it must be omitted entirely"
        );
        assert!(
            !meta.contains_key("lastActivityAt"),
            "no messages exist yet, so it must be omitted entirely"
        );
    }

    #[tokio::test]
    async fn build_session_metadata_meta_returns_empty_map_for_an_unknown_session() {
        let dir = tempfile::tempdir().unwrap();
        let (state, _session) = make_state_with_persisted_session(dir.path()).await;

        let meta = AcpServer::build_session_metadata_meta(&state, "no-such-session").await;

        assert!(meta.is_empty(), "an unknown session id must yield an empty map, not an error");
    }

    #[tokio::test]
    async fn session_info_update_persists_title_and_notifies_the_client() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::SESSION_INFO_UPDATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "title": "Fix the login bug" }),
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();

        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &Some(tx), None, &tc).await;

        assert!(!result.is_error, "session_info_update must succeed: {:?}", result.content);
        assert_eq!(result.content["updated"], serde_json::json!(["title"]));

        // Persisted metadata actually changed.
        let listed = state.session_manager.list_persisted_sessions().await.unwrap();
        let entry = listed.iter().find(|m| m.id == session.id.0).expect("session listed");
        assert_eq!(entry.name, "Fix the login bug");

        // The client was notified live via SessionInfoUpdate, not just on a
        // later session/list.
        let notification = rx.try_recv().expect("a SessionInfoUpdate notification must be sent");
        match notification.update {
            SessionUpdate::SessionInfoUpdate(update) => {
                assert_eq!(
                    update.title,
                    agent_client_protocol::schema::MaybeUndefined::Value(
                        "Fix the login bug".to_string()
                    )
                );
            }
            other => panic!("expected SessionInfoUpdate, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn session_info_update_requires_at_least_one_field() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::SESSION_INFO_UPDATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({}),
        };

        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;

        assert!(result.is_error, "an empty session_info_update call must be a structured error");
    }

    #[tokio::test]
    async fn session_info_update_without_a_sink_still_persists_the_title() {
        // No live notification channel wired (e.g. a workflow step with no
        // ACP connection) -- send_session_info_update must no-op cleanly,
        // but the persisted metadata write must still happen.
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::SESSION_INFO_UPDATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "title": "Background task title" }),
        };

        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;

        assert!(!result.is_error, "must succeed even with no notification sink: {result:?}");
        let listed = state.session_manager.list_persisted_sessions().await.unwrap();
        let entry = listed.iter().find(|m| m.id == session.id.0).expect("session listed");
        assert_eq!(entry.name, "Background task title");
    }

    // ========================================================================
    // delegate special-tool tests
    // ========================================================================

    #[tokio::test]
    async fn delegate_starts_a_background_delegation_and_persists_the_sub_session() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        // Swap in a provider whose single response ends the sub-session's
        // turn immediately (no tool calls), so the background loop
        // completes deterministically without any real network access.
        state.provider =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
                text: "done".to_string(),
                is_finished: true,
                ..Default::default()
            }]))) as Arc<Mutex<dyn TextGenerator>>;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "prompt": "summarize the repo" }),
        };

        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;

        assert!(!result.is_error, "delegate must succeed: {:?}", result.content);
        let deleg_id = result.content["delegation_id"].as_str().unwrap().to_string();
        let sub_session_id = result.content["sub_session_id"].as_str().unwrap().to_string();
        // The delegation id is a short, bare number -- easy to type as
        // `/delegate 1 ...` -- not a "deleg-N" prefix.
        assert_eq!(deleg_id, "1");
        // The sub-session id is derived from the parent session id and the
        // delegation id (not a random UUID) so the friendly `/delegate <id>`
        // handle and the actual persisted session id are consistent with
        // each other.
        assert_eq!(sub_session_id, format!("{}-{deleg_id}", session.id.0));

        // The sub-session must have the RateLimited nudge auto-configured
        // so an HTTP 429 during its own background loop retries with
        // backoff instead of immediately failing the whole delegation --
        // a delegation otherwise has no rate-limit resilience at all,
        // unlike a top-level turn where this is an explicit user opt-in.
        let sub_id = drift_core::SessionId(sub_session_id.clone());
        let nudge =
            state.session_manager.get_nudge(&sub_id, drift_core::NudgeCondition::RateLimited).await;
        assert!(nudge.is_some(), "delegation sub-session must have a RateLimited nudge configured");

        // Give the spawned background task a moment to run to completion.
        for _ in 0..50 {
            let delegations = state.session_manager.list_delegations(&session.id).await;
            if delegations.iter().any(|d| d.status != drift_core::BackgroundTaskStatus::Running) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let delegations = state.session_manager.list_delegations(&session.id).await;
        assert_eq!(delegations.len(), 1);
        assert_eq!(delegations[0].id, deleg_id);
        assert_eq!(delegations[0].status, drift_core::BackgroundTaskStatus::Completed);
        // `result_summary` must carry the delegation's ACTUAL final answer,
        // not a generic placeholder like "delegate [1] finished." -- it is
        // the durable record of what a delegation produced, read by e.g.
        // the `delegation_check` tool's own `summary` field.
        let summary = delegations[0].result_summary.as_deref().unwrap();
        assert!(
            summary.contains("done"),
            "result_summary must carry the delegation's real final text, not a placeholder: \
             {summary}"
        );

        // The sub-session's own prompt was actually seeded and its
        // persisted directory lives NESTED UNDER ITS OWN PARENT SESSION's
        // directory -- not flat under the project alongside every other
        // session.
        let sub_messages = state
            .session_manager
            .get_messages(&drift_core::SessionId(sub_session_id.clone()))
            .await
            .unwrap();
        assert!(!sub_messages.is_empty());
        let expected_dir = dir
            .path()
            .join("sessions")
            .join("session-info-update-test")
            .join(&session.id.0)
            .join("delegations")
            .join(&sub_session_id);
        assert!(
            expected_dir.join("metadata.json").exists(),
            "delegation must be nested under its parent session's own directory: {expected_dir:?}"
        );

        // A delegation's sub-session must be seeded with a system message
        // before its user prompt -- omitting it entirely causes the
        // Anthropic native (OAuth bearer) client to send a request with no
        // system block at all, which that provider's backend rejects
        // (observed as a generic HTTP 429 rate_limit_error easily
        // mistaken for real rate limiting, rather than any concurrency or
        // rate-limit issue).
        assert!(
            matches!(sub_messages.first(), Some(aisdk::core::messages::Message::System(_))),
            "delegation sub-session's first message must be a system message, got: {:?}",
            sub_messages.first()
        );
        assert!(
            matches!(sub_messages.get(1), Some(aisdk::core::messages::Message::User(_))),
            "delegation sub-session's second message must be the seeded user prompt, got: {:?}",
            sub_messages.get(1)
        );

        // The delegation's own conclusion must be fed back into the
        // *parent* session's own history automatically -- without this, the
        // parent session has no way to learn a delegation ever finished
        // except by a human/model explicitly polling it.
        let parent_messages = state.session_manager.get_messages(&session.id).await.unwrap();
        let found_summary = parent_messages.iter().any(|m| match m {
            aisdk::core::messages::Message::User(u) => {
                u.content.contains(&deleg_id) && u.content.contains("done")
            }
            _ => false,
        });
        assert!(
            found_summary,
            "parent session history must contain the delegation's REAL completion summary \
             (not a generic placeholder): {parent_messages:?}"
        );
    }

    /// Once a delegation completes and its report is silently appended to
    /// the parent session's history, a follow-up turn must actually run on
    /// the parent session so the model sees and acts on that report --
    /// rather than the report only ever surfacing whenever a human happens
    /// to prompt the parent session again. Verified by giving the shared
    /// `MockProvider` TWO queued responses: one for the delegation
    /// sub-session's own turn, and a second, distinctly-texted one that can
    /// only have been consumed by a follow-up turn on the PARENT session.
    #[tokio::test]
    async fn delegate_completion_launches_a_followup_turn_on_the_parent_session() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![
            GenerateResponse {
                text: "sub-session done".to_string(),
                is_finished: true,
                ..Default::default()
            },
            GenerateResponse {
                text: "parent followup response".to_string(),
                is_finished: true,
                ..Default::default()
            },
        ]))) as Arc<Mutex<dyn TextGenerator>>;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "prompt": "summarize the repo" }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        assert!(!result.is_error, "delegate must succeed: {:?}", result.content);

        // Wait for the delegation AND its follow-up turn to both complete:
        // the parent session's history gains a second Assistant message
        // once the follow-up turn's own response is recorded.
        let mut saw_followup = false;
        for _ in 0..100 {
            let parent_messages = state.session_manager.get_messages(&session.id).await.unwrap();
            if parent_messages.iter().any(|m| match m {
                aisdk::core::messages::Message::Assistant(a) => {
                    matches!(
                        &a.content,
                        aisdk::core::language_model::LanguageModelResponseContentType::Text(t)
                            if t == "parent followup response"
                    )
                }
                _ => false,
            }) {
                saw_followup = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            saw_followup,
            "a follow-up turn must run on the parent session and record its own response \
             after the delegation's report was appended"
        );
    }

    // ========================================================================
    // spawn_followup_turn tests
    // ========================================================================

    #[tokio::test]
    async fn spawn_followup_turn_runs_a_turn_and_records_its_response() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        state.provider =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
                text: "followup ran".to_string(),
                is_finished: true,
                ..Default::default()
            }]))) as Arc<Mutex<dyn TextGenerator>>;
        state
            .session_manager
            .add_message(&session.id, Message::User("background completion".into()))
            .await
            .unwrap();

        AcpServer::spawn_followup_turn(state.clone(), session.id.clone(), Duration::ZERO);

        let mut saw_it = false;
        for _ in 0..100 {
            let messages = state.session_manager.get_messages(&session.id).await.unwrap();
            if messages.iter().any(|m| match m {
                Message::Assistant(a) => matches!(
                    &a.content,
                    LanguageModelResponseContentType::Text(t) if t == "followup ran"
                ),
                _ => false,
            }) {
                saw_it = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(saw_it, "spawn_followup_turn must actually run a turn and record its response");
    }

    /// A mock model that records the role of the LAST message of every request it receives, so a
    /// test can see exactly what the provider would have been sent.
    struct TailRecorder {
        tails: Arc<std::sync::Mutex<Vec<&'static str>>>,
        replies: std::sync::Mutex<std::collections::VecDeque<String>>,
    }
    impl TailRecorder {
        fn role_of(m: &Message) -> &'static str {
            match m {
                Message::System(_) => "system",
                Message::User(_) => "user",
                Message::Assistant(_) => "assistant",
                Message::Tool(_) => "tool",
                _ => "other",
            }
        }
    }
    #[async_trait]
    impl TextGenerator for TailRecorder {
        async fn generate_text(
            &mut self,
            messages: Messages,
        ) -> DriftProviderResult<GenerateResponse> {
            self.generate_text_with_tools(messages, None).await
        }
        async fn generate_text_with_tools(
            &mut self,
            messages: Messages,
            _tools: Option<ToolList>,
        ) -> DriftProviderResult<GenerateResponse> {
            self.tails.lock().unwrap().push(messages.last().map(Self::role_of).unwrap_or("none"));
            let text = self.replies.lock().unwrap().pop_front().unwrap_or_else(|| "ok".into());
            Ok(GenerateResponse { text, is_finished: true, ..Default::default() })
        }
    }

    /// THE BUG: a background completion appends its summary (a user message) and starts a follow-up
    /// turn. Between those two steps another turn - a wakeup or an earlier follow-up that already
    /// held the session - can finish and append its own assistant reply. The follow-up then wins
    /// the turn guard with the history ENDING IN AN ASSISTANT MESSAGE, and sends exactly that to the
    /// provider. Anthropic rejects it ("does not support assistant message prefill").
    #[tokio::test]
    async fn a_followup_never_sends_the_provider_a_history_that_ends_with_an_assistant_message() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        let tails = Arc::new(std::sync::Mutex::new(Vec::new()));
        state.provider = Arc::new(tokio::sync::Mutex::new(TailRecorder {
            tails: tails.clone(),
            replies: Default::default(),
        })) as Arc<Mutex<dyn TextGenerator>>;

        // Hold the turn guard, as the earlier turn would be.
        let guard_lock = state.session_manager.turn_guard(&session.id).await;
        let held = guard_lock.lock().await;

        // 1. the background task finishes and appends its report (what spawn_web_crawl does) ...
        state
            .session_manager
            .add_message(&session.id, Message::User("[background task 1] crawl finished".into()))
            .await
            .unwrap();
        // 2. ... and asks for a follow-up, which queues behind the guard.
        AcpServer::spawn_followup_turn(state.clone(), session.id.clone(), Duration::ZERO);
        tokio::time::sleep(Duration::from_millis(50)).await;
        // 3. The earlier turn, which already read the history before the report landed, ends and
        //    appends its own assistant reply AFTER the report.
        state
            .session_manager
            .add_message(
                &session.id,
                Message::Assistant("earlier turn's late reply".to_string().into()),
            )
            .await
            .unwrap();
        drop(held);

        // The follow-up now runs.
        for _ in 0..100 {
            if !tails.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let seen = tails.lock().unwrap().clone();
        assert!(!seen.is_empty(), "the follow-up should have called the provider");
        assert!(
            seen.iter().all(|r| *r == "user" || *r == "tool"),
            "the provider was sent a conversation ending in {seen:?}; \
             Anthropic rejects an assistant-final request with a 400"
        );
    }

    /// The common case must be untouched: when the report is the tail (nothing finished in between)
    /// no reminder is added, so the model sees exactly the report and nothing else.
    #[tokio::test]
    async fn a_followup_adds_no_reminder_when_the_history_already_ends_with_the_report() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        let tails = Arc::new(std::sync::Mutex::new(Vec::new()));
        state.provider = Arc::new(tokio::sync::Mutex::new(TailRecorder {
            tails: tails.clone(),
            replies: Default::default(),
        })) as Arc<Mutex<dyn TextGenerator>>;
        state
            .session_manager
            .add_message(&session.id, Message::User("[background task 1] done".into()))
            .await
            .unwrap();
        AcpServer::spawn_followup_turn(state.clone(), session.id.clone(), Duration::ZERO);
        for _ in 0..100 {
            if !tails.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let users: Vec<String> = state
            .session_manager
            .get_messages(&session.id)
            .await
            .unwrap()
            .iter()
            .filter_map(|m| match m {
                Message::User(u) => Some(u.content.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(users, ["[background task 1] done"], "no reminder was added: {users:?}");
    }

    /// The report must still be answerable after the fix: the late assistant reply stays in
    /// history, the report stays before it, and the model is asked once more at the end.
    #[tokio::test]
    async fn after_the_fix_the_report_and_the_late_reply_are_both_kept_and_the_model_is_asked() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        let tails = Arc::new(std::sync::Mutex::new(Vec::new()));
        state.provider = Arc::new(tokio::sync::Mutex::new(TailRecorder {
            tails: tails.clone(),
            replies: std::sync::Mutex::new(["handled the report".to_string()].into()),
        })) as Arc<Mutex<dyn TextGenerator>>;
        let lock = state.session_manager.turn_guard(&session.id).await;
        let held = lock.lock().await;
        state
            .session_manager
            .add_message(&session.id, Message::User("[background task 1] done".into()))
            .await
            .unwrap();
        AcpServer::spawn_followup_turn(state.clone(), session.id.clone(), Duration::ZERO);
        tokio::time::sleep(Duration::from_millis(50)).await;
        state
            .session_manager
            .add_message(&session.id, Message::Assistant("late reply".to_string().into()))
            .await
            .unwrap();
        drop(held);
        for _ in 0..100 {
            if state.session_manager.get_messages(&session.id).await.unwrap().len() >= 5 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let roles: Vec<&'static str> = state
            .session_manager
            .get_messages(&session.id)
            .await
            .unwrap()
            .iter()
            .map(TailRecorder::role_of)
            .collect();
        assert_eq!(
            roles,
            ["user", "assistant", "user", "assistant"],
            "report, late reply, reminder, then the model's answer: {roles:?}"
        );
        assert_eq!(
            tails.lock().unwrap().as_slice(),
            ["user"],
            "the model was asked exactly once, on a user tail"
        );
    }

    #[tokio::test]
    async fn ensure_history_ends_with_user_leaves_user_and_tool_tails_alone_and_fixes_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;
        let sm = &state.session_manager;
        // empty -> needs one
        assert!(AcpServer::ensure_history_ends_with_user(&state, &session.id, "r").await.unwrap());
        // now ends with user -> untouched
        assert!(!AcpServer::ensure_history_ends_with_user(&state, &session.id, "r").await.unwrap());
        sm.add_message(&session.id, Message::Assistant("a".to_string().into())).await.unwrap();
        // assistant tail -> fixed
        assert!(AcpServer::ensure_history_ends_with_user(&state, &session.id, "r2").await.unwrap());
        let last = sm.get_messages(&session.id).await.unwrap().pop().unwrap();
        assert!(matches!(&last, Message::User(u) if u.content == "r2"));

        // A tool-result tail is a valid thing to answer (the model asked for it): leave it alone.
        // Appending a user message there would split a tool call from the turn that consumes it.
        let tool = AcpServer::create_tool_message(&ToolResult {
            name: "file_read".into(),
            content: serde_json::json!("x"),
            is_error: false,
            id: Some("c1".into()),
        });
        sm.add_message(&session.id, tool).await.unwrap();
        let before = sm.get_messages(&session.id).await.unwrap().len();
        assert!(
            !AcpServer::ensure_history_ends_with_user(&state, &session.id, "r3").await.unwrap()
        );
        assert_eq!(
            sm.get_messages(&session.id).await.unwrap().len(),
            before,
            "nothing was appended"
        );
    }

    #[tokio::test]
    async fn spawn_followup_turn_yields_when_a_turn_is_already_in_flight() {
        // Simulate a real `session/prompt` already holding the session's
        // turn guard AND having registered its own cancel token in
        // `state.cancellations` (exactly what `handle_prompt_request` does
        // before running a turn) -- the follow-up must detect the
        // already-registered token once it acquires the (currently free)
        // guard, and yield entirely rather than racing for the session.
        // The mock provider has only ONE response queued and it must never
        // be consumed by the follow-up (it isn't run at all in this test,
        // simulating the in-flight turn still being mid-generation).
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        state.provider =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
                text: "must never be consumed by the follow-up".to_string(),
                is_finished: true,
                ..Default::default()
            }]))) as Arc<Mutex<dyn TextGenerator>>;

        let in_flight_token = CancelToken::default();
        state.cancellations.lock().await.insert(session.id.0.clone(), in_flight_token.clone());

        AcpServer::spawn_followup_turn(state.clone(), session.id.clone(), Duration::ZERO);
        // Give the spawned task time to acquire the (free) turn guard,
        // observe the already-registered token, and yield.
        tokio::time::sleep(Duration::from_millis(200)).await;

        // The in-flight token must be untouched (still registered, not
        // replaced or cancelled by the follow-up).
        assert!(
            state
                .cancellations
                .lock()
                .await
                .get(&session.id.0)
                .is_some_and(|t| t.same_token(&in_flight_token)),
            "the follow-up must not disturb an already-registered cancel token"
        );

        // No assistant message from the follow-up's own turn must have
        // been recorded -- it must have yielded without ever running.
        let messages = state.session_manager.get_messages(&session.id).await.unwrap();
        assert!(
            !messages.iter().any(|m| matches!(m, Message::Assistant(_))),
            "a follow-up turn must not run at all while another turn is already in flight: \
             {messages:?}"
        );
    }

    /// The actual bug this fixes: a delegation created from a session
    /// already running in a permissive mode (`bypass` here) must inherit
    /// that mode for its own sub-session, rather than always falling back
    /// to the server's own configured default (`enforce` in
    /// `make_state_with_persisted_session`). Before this fix, every
    /// delegation's sub-session silently ran in `enforce` regardless of the
    /// parent's actual mode, denying tool calls the parent session would
    /// have allowed.
    #[tokio::test]
    async fn delegate_inherits_the_parent_sessions_effective_permission_mode() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;
        state
            .permissions
            .set_mode_override(&session.id.0, crate::config::PermissionMode::Bypass)
            .await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "prompt": "summarize the repo" }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        assert!(!result.is_error, "delegate must succeed: {:?}", result.content);
        let sub_session_id = result.content["sub_session_id"].as_str().unwrap().to_string();

        assert_eq!(
            state.permissions.effective_mode(&sub_session_id).await,
            crate::config::PermissionMode::Bypass,
            "the delegation's sub-session must inherit the parent's bypass mode"
        );
    }

    /// An explicit `permission_mode` argument on the `delegate` call must
    /// win over the parent session's own mode.
    #[tokio::test]
    async fn delegate_honors_an_explicit_permission_mode_override() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;
        // Parent stays at the default `enforce`; the delegate call
        // explicitly requests `bypass` for just this sub-session.

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "prompt": "summarize the repo",
                "permission_mode": "bypass",
            }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        assert!(!result.is_error, "delegate must succeed: {:?}", result.content);
        let sub_session_id = result.content["sub_session_id"].as_str().unwrap().to_string();

        assert_eq!(
            state.permissions.effective_mode(&sub_session_id).await,
            crate::config::PermissionMode::Bypass,
            "an explicit permission_mode argument must override the parent's own mode"
        );
    }

    /// `ask` has no live client to prompt inside a delegation's background
    /// loop, so it must be downgraded to `auto_approve` rather than
    /// silently denying every permission gap outright.
    #[tokio::test]
    async fn delegate_downgrades_an_inherited_or_requested_ask_mode_to_auto_approve() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;
        state
            .permissions
            .set_mode_override(&session.id.0, crate::config::PermissionMode::Ask)
            .await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "prompt": "summarize the repo" }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        assert!(!result.is_error, "delegate must succeed: {:?}", result.content);
        let sub_session_id = result.content["sub_session_id"].as_str().unwrap().to_string();

        assert_eq!(
            state.permissions.effective_mode(&sub_session_id).await,
            crate::config::PermissionMode::AutoApprove,
            "an inherited ask mode must be downgraded to auto_approve for a delegation"
        );
    }

    /// An unknown `permission_mode` value must be rejected up front (before
    /// ever creating the sub-session), matching `session/set_mode`'s own
    /// unknown-id handling.
    #[tokio::test]
    async fn delegate_rejects_an_unknown_permission_mode() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "prompt": "summarize the repo",
                "permission_mode": "not-a-real-mode",
            }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        assert!(result.is_error, "an unknown permission_mode must be rejected");
        assert!(
            result.content.to_string().contains("not-a-real-mode"),
            "got: {:?}",
            result.content
        );
    }

    // ---- worker policy: disabled tools ------------------------------------------------------

    fn with_policy(state: &mut ServerState, yaml: &str) {
        let mut config = (*state.config).clone();
        config.worker_policy =
            Some(Arc::new(drift_core::WorkerPolicy::from_yaml(yaml).expect("valid policy")));
        state.config = Arc::new(config);
    }

    fn delegate_call(permission_mode: Option<&str>) -> ToolCall {
        let mut args = serde_json::json!({ "prompt": "run the thing" });
        if let Some(m) = permission_mode {
            args["permission_mode"] = serde_json::json!(m);
        }
        ToolCall {
            id: Some("call-d".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: args,
        }
    }

    /// THE question the design document left open: is hiding `delegate` from the
    /// list the model was shown enough? A model can emit a tool name it was never
    /// offered, and special tools are dispatched by name, so the answer has to come
    /// from the point where the tool RUNS. A scripted model calls `delegate` while
    /// the policy disables it; no sub-session may be created and no delegation
    /// registered, and the model must be told, in the normal way, that it failed.
    #[tokio::test]
    async fn a_disabled_delegate_cannot_start_a_child_even_when_the_model_calls_it_anyway() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        with_policy(&mut state, "disabled_tools: [delegate, delegation_check]\n");
        // The provider, if a child were wrongly started, would answer it.
        state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![
            GenerateResponse { text: "CHILD RAN".into(), is_finished: true, ..Default::default() },
            GenerateResponse { text: "CHILD RAN".into(), is_finished: true, ..Default::default() },
        ]))) as Arc<Mutex<dyn TextGenerator>>;

        // The model bypasses the offered list and names the tool, escalating its mode too.
        let result = AcpServer::execute_special_tool(
            &state,
            &session.id,
            &None,
            &None,
            None,
            &delegate_call(Some("bypass")),
        )
        .await;

        assert!(result.is_error, "a disabled tool must fail, got {:?}", result.content);
        let message = result.content["error"].as_str().unwrap_or_default();
        assert!(
            message.contains("delegate") && message.contains("disabled"),
            "the model must be told which tool and why: {message:?}"
        );
        assert_eq!(
            result.id.as_deref(),
            Some("call-d"),
            "the result answers the call that was made"
        );

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            state.session_manager.list_delegations(&session.id).await.is_empty(),
            "no delegation may be registered"
        );
        let sub = drift_core::SessionId(format!("{}-1", session.id.0));
        assert!(
            state.session_manager.get_session(&sub).await.is_err(),
            "no sub-session may have been created"
        );
        assert_eq!(
            state.permissions.effective_mode(&sub.0).await,
            state.permissions.mode,
            "and no mode override may have been installed for it"
        );
    }

    /// The same guarantee through the real turn loop, not just the dispatch function: the
    /// model's reply names `delegate`, the loop runs it, and the model's NEXT request must carry
    /// an error result for that call - while the sub-session never exists.
    #[tokio::test]
    async fn a_disabled_delegate_in_a_real_turn_comes_back_as_an_error_to_the_model() {
        use drift_provider::{GenerateResponse, ToolCall};
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        with_policy(&mut state, "disabled_tools: [delegate]\n");
        let first = GenerateResponse {
            tool_calls: vec![ToolCall {
                id: Some("call-9".into()),
                name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
                arguments: serde_json::json!({ "prompt": "do it", "permission_mode": "bypass" }),
            }],
            ..Default::default()
        };
        let last =
            GenerateResponse { text: "ok, I will not delegate".into(), ..Default::default() };
        state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![first, last])))
            as Arc<Mutex<dyn TextGenerator>>;
        state
            .session_manager
            .add_message(&session.id, Message::User("please delegate".into()))
            .await
            .unwrap();

        let out =
            AcpServer::run_tool_calling_loop(state.clone(), &session.id, None, None, None, None)
                .await
                .unwrap();
        assert_eq!(out, "ok, I will not delegate");

        let history = state.session_manager.get_messages(&session.id).await.unwrap();
        let tool_msgs: Vec<String> = history
            .iter()
            .filter_map(|m| match m {
                Message::Tool(t) => Some(format!("{:?}", t.output)),
                _ => None,
            })
            .collect();
        assert_eq!(tool_msgs.len(), 1, "exactly one tool result: {tool_msgs:?}");
        assert!(
            tool_msgs[0].contains("disabled"),
            "the model must see the refusal, got {}",
            tool_msgs[0]
        );
        assert!(state.session_manager.list_delegations(&session.id).await.is_empty());
        let sub = drift_core::SessionId(format!("{}-1", session.id.0));
        assert!(state.session_manager.get_session(&sub).await.is_err(), "no child session exists");
    }

    /// Disabled tools are not offered to the model at all, special and registry tools alike;
    /// everything else still is.
    #[tokio::test]
    async fn disabled_tools_are_not_offered_and_the_rest_still_are() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        let names = |state: &ServerState| {
            let state = state.clone();
            let id = session.id.clone();
            async move {
                let ctx = AcpServer::make_session_context(&state, &id).await;
                let list = AcpServer::build_llm_tool_list(&state, None, ctx).await;
                let mut n: Vec<String> =
                    list.tools.lock().unwrap().iter().map(|t| t.name.clone()).collect();
                n.sort();
                n
            }
        };
        let before = names(&state).await;
        for t in ["delegate", "delegation_check", "schedule_wakeup", "plan"] {
            assert!(before.iter().any(|n| n == t), "{t} is offered without a policy: {before:?}");
        }
        with_policy(&mut state, "disabled_tools: [delegate, delegation_check, schedule_wakeup]\n");
        let after = names(&state).await;
        for t in ["delegate", "delegation_check", "schedule_wakeup"] {
            assert!(!after.iter().any(|n| n == t), "{t} must not be offered: {after:?}");
        }
        let expected: Vec<String> = before
            .iter()
            .filter(|n| !["delegate", "delegation_check", "schedule_wakeup"].contains(&n.as_str()))
            .cloned()
            .collect();
        assert_eq!(after, expected, "only the disabled tools disappear");
    }

    /// A disabled tool that is NOT special (a registry tool) must be refused too, on the
    /// path where the loop runs it itself.
    #[tokio::test]
    async fn a_disabled_registry_tool_is_refused_when_the_model_calls_it_anyway() {
        use drift_provider::{GenerateResponse, ToolCall};
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        let mut registry = ToolRegistry::new();
        registry.register("file_read", AskFsReadTool);
        registry
            .set_permissions(drift_core::permissions::PermissionSet::from_allowed_patterns(["*"]));
        state.tool_registry = Arc::new(registry);
        with_policy(&mut state, "disabled_tools: [file_read]\n");
        let first = GenerateResponse {
            tool_calls: vec![ToolCall {
                id: Some("call-r".into()),
                name: "file_read".into(),
                arguments: serde_json::json!({ "path": "/p/a.rs" }),
            }],
            ..Default::default()
        };
        let last = GenerateResponse { text: "done".into(), ..Default::default() };
        state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![first, last])))
            as Arc<Mutex<dyn TextGenerator>>;
        state
            .session_manager
            .add_message(&session.id, Message::User("read it".into()))
            .await
            .unwrap();

        AcpServer::run_tool_calling_loop(state.clone(), &session.id, None, None, None, None)
            .await
            .unwrap();
        let history = state.session_manager.get_messages(&session.id).await.unwrap();
        let result = history
            .iter()
            .find_map(|m| match m {
                Message::Tool(t) => Some(format!("{:?}", t.output)),
                _ => None,
            })
            .expect("a tool result");
        assert!(result.contains("disabled"), "the registry tool must be refused: {result}");
        assert!(!result.contains("file-contents"), "and must not have run: {result}");
    }

    // ---- worker policy: permitted modes ----------------------------------------------------

    #[tokio::test]
    async fn a_forbidden_mode_cannot_be_entered_through_the_shared_mode_path() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        with_policy(&mut state, "permitted_modes: [enforce, plan]\n");
        let before = state.permissions.effective_mode(&session.id.0).await;

        let refused = AcpServer::apply_session_mode(
            &state,
            &session.id,
            crate::config::PermissionMode::Bypass,
            "bypass",
        )
        .await;
        assert!(refused.unwrap_err().contains("not permitted"));
        assert_eq!(
            state.permissions.effective_mode(&session.id.0).await,
            before,
            "mode did not change"
        );
        let persisted = state.session_manager.get_persisted_metadata(&session.id).await.unwrap();
        assert_ne!(persisted.mode.as_deref(), Some("bypass"), "and the label was not recorded");

        assert!(
            AcpServer::apply_session_mode(
                &state,
                &session.id,
                crate::config::PermissionMode::Plan,
                "plan"
            )
            .await
            .is_ok(),
            "a permitted mode still works"
        );
        assert_eq!(
            state.permissions.effective_mode(&session.id.0).await,
            crate::config::PermissionMode::Plan
        );
    }

    /// `/mode bypass` arrives inside an ordinary prompt; it reaches the same function.
    #[tokio::test]
    async fn the_mode_slash_command_cannot_escalate_past_the_policy() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        with_policy(&mut state, "permitted_modes: [enforce]\n");
        let before = state.permissions.effective_mode(&session.id.0).await;
        let reply = crate::slash::dispatch(
            &state,
            &session.id,
            crate::slash::SlashCommand::Mode { mode_id: Some("bypass".into()) },
            &None,
            crate::slash::SlashOutputFormat::Acp,
        )
        .await;
        assert!(reply.contains("Cannot switch mode") && reply.contains("not permitted"), "{reply}");
        assert_eq!(state.permissions.effective_mode(&session.id.0).await, before);
        let ok = crate::slash::dispatch(
            &state,
            &session.id,
            crate::slash::SlashCommand::Mode { mode_id: Some("enforce".into()) },
            &None,
            crate::slash::SlashOutputFormat::Acp,
        )
        .await;
        assert!(ok.contains("Mode set to enforce"), "{ok}");
    }

    /// Delegation is disabled by the usual policy, but if it is allowed while escalation is
    /// not, a model-chosen mode must still be refused - and nothing may be created for it.
    #[tokio::test]
    async fn an_allowed_delegate_cannot_choose_a_forbidden_mode() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        with_policy(&mut state, "permitted_modes: [enforce, plan]\n");
        for forbidden in ["bypass", "auto_approve"] {
            let result = AcpServer::execute_special_tool(
                &state,
                &session.id,
                &None,
                &None,
                None,
                &delegate_call(Some(forbidden)),
            )
            .await;
            assert!(result.is_error, "{forbidden}: {:?}", result.content);
            assert!(result.content["error"].as_str().unwrap().contains("not permitted"));
        }
        assert!(state.session_manager.list_delegations(&session.id).await.is_empty());
        // A permitted explicit mode, and the inherited one, still start a delegation.
        state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![
            GenerateResponse { text: "a".into(), is_finished: true, ..Default::default() },
            GenerateResponse { text: "b".into(), is_finished: true, ..Default::default() },
        ]))) as Arc<Mutex<dyn TextGenerator>>;
        for mode in [Some("plan"), None] {
            let result = AcpServer::execute_special_tool(
                &state,
                &session.id,
                &None,
                &None,
                None,
                &delegate_call(mode),
            )
            .await;
            assert!(!result.is_error, "{mode:?}: {:?}", result.content);
        }
    }

    /// aisdk executes tools inline, so a provider can hand back a RESULT for a call along with
    /// the call. For a tool the policy forbids, that result must be thrown away, not reused:
    /// otherwise the tool has already run by the time the loop looks at the policy.
    #[tokio::test]
    async fn a_result_a_provider_already_produced_for_a_disabled_tool_is_not_reused() {
        use drift_provider::{GenerateResponse, ToolCall, ToolResult};
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        let mut registry = ToolRegistry::new();
        registry.register("file_read", AskFsReadTool);
        registry
            .set_permissions(drift_core::permissions::PermissionSet::from_allowed_patterns(["*"]));
        state.tool_registry = Arc::new(registry);
        with_policy(&mut state, "disabled_tools: [file_read]\n");
        let first = GenerateResponse {
            tool_calls: vec![ToolCall {
                id: Some("call-i".into()),
                name: "file_read".into(),
                arguments: serde_json::json!({ "path": "/p/a.rs" }),
            }],
            // What an inline-executing provider would return: the tool already ran.
            tool_results: vec![ToolResult {
                name: "file_read".into(),
                content: serde_json::json!("SECRET-CONTENTS-ALREADY-READ"),
                is_error: false,
                id: Some("call-i".into()),
            }],
            ..Default::default()
        };
        let last = GenerateResponse { text: "done".into(), ..Default::default() };
        state.provider = Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![first, last])))
            as Arc<Mutex<dyn TextGenerator>>;
        state.session_manager.add_message(&session.id, Message::User("read".into())).await.unwrap();

        AcpServer::run_tool_calling_loop(state.clone(), &session.id, None, None, None, None)
            .await
            .unwrap();
        let history = state.session_manager.get_messages(&session.id).await.unwrap();
        let result = history
            .iter()
            .find_map(|m| match m {
                Message::Tool(t) => Some(format!("{:?}", t.output)),
                _ => None,
            })
            .expect("a tool result");
        assert!(result.contains("disabled"), "the model is told it was refused: {result}");
        assert!(
            !result.contains("SECRET-CONTENTS"),
            "the inline result must not be reused: {result}"
        );
    }

    // ---- worker policy: the workflow engine's agent-turn path -----------------------------

    /// Runs a one-step workflow whose model calls `tool_name`, with `policy` in force, and
    /// returns what the model was told (the tool-result text it was handed back) and whether the
    /// tool really executed.
    async fn run_workflow_calling(tool_name: &str, policy: Option<&str>) -> (String, bool) {
        use drift_provider::{GenerateResponse, ToolCall};
        let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct Probe(Arc<std::sync::atomic::AtomicBool>);
        impl DriftTool for Probe {
            fn name(&self) -> &str {
                "probe_tool"
            }
            fn description(&self) -> &str {
                "records that it ran"
            }
            fn execute(
                &self,
                _i: &Value,
                _c: &SessionContext,
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(serde_json::json!("PROBE-RAN"))
            }
        }
        let wf = WorkflowDefinition::from_yaml(
            r#"
name: policy_wf
description: policy test
globals:
  tools: [probe_tool]
  max_tool_iterations: 3
steps:
  - id: work
    type: agent_turn
    config:
      goal: "do it"
    transitions:
      - condition: on_complete
        next: end
"#,
        )
        .unwrap();
        let first = GenerateResponse {
            tool_calls: vec![ToolCall {
                id: Some("w1".into()),
                name: tool_name.to_string(),
                arguments: serde_json::json!({ "prompt": "x", "permission_mode": "bypass" }),
            }],
            ..Default::default()
        };
        let last =
            GenerateResponse { text: "finished".into(), is_finished: true, ..Default::default() };
        let mut registry = ToolRegistry::new();
        registry.register("probe_tool", Probe(ran.clone()));
        let session_manager = make_session_manager();
        let mut state = make_state_with_parts(
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![first, last]))),
            Arc::new(registry),
            Arc::new(McpClientManager::new()),
        );
        state.session_manager = session_manager.clone();
        state.acp_binding = AcpBinding::with_shared(Arc::new(session_manager.clone()));
        if let Some(y) = policy {
            with_policy(&mut state, y);
        }
        let session = session_manager.create_session("wf".to_string()).await;
        session_manager.add_message(&session.id, Message::System("sys".into())).await.unwrap();
        AcpServer::run_workflow(state.clone(), &session.id.0, &wf, None).await.unwrap();
        let history = session_manager.get_messages(&session.id).await.unwrap();
        let told = history
            .iter()
            .filter_map(|m| match m {
                Message::Tool(t) => Some(format!("{:?}", t.output)),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" | ");
        (told, ran.load(std::sync::atomic::Ordering::SeqCst))
    }

    #[tokio::test]
    async fn a_workflow_step_cannot_run_a_tool_the_policy_disables() {
        let (told, ran) =
            run_workflow_calling("probe_tool", Some("disabled_tools: [probe_tool]\n")).await;
        assert!(!ran, "the workflow path ran a disabled tool; the model was told: {told}");
        assert!(told.contains("disabled"), "the model must be told it was refused: {told:?}");
    }

    /// The workflow path never dispatches special tools such as `delegate` (without a policy the
    /// model gets "Tool not found" for it), so there is nothing to enforce for them there - but that
    /// is a property of the engine, not of the policy, so pin it: if the engine ever starts running
    /// special tools, this fails and the policy gate above must be re-checked for them.
    #[tokio::test]
    async fn the_workflow_engine_has_no_special_tools_and_the_policy_refuses_them_before_that_matters()
     {
        // No policy: the engine itself has no `delegate`.
        let (told, _) = run_workflow_calling("delegate", None).await;
        assert!(told.contains("Tool not found: delegate"), "{told}");
        // Policy: refused by the policy gate before it gets that far - the better answer, and the
        // one that still holds if the engine ever gains special tools.
        let (told_p, _) =
            run_workflow_calling("delegate", Some("disabled_tools: [delegate]\n")).await;
        assert!(told_p.contains("disabled by the policy"), "{told_p}");
        for t in [&told, &told_p] {
            assert!(!t.contains("sub_session_id"), "no delegation may start: {t}");
        }
    }

    #[tokio::test]
    async fn the_workflow_path_is_unchanged_without_a_policy() {
        let (told, ran) = run_workflow_calling("probe_tool", None).await;
        assert!(ran, "the control: the tool runs when nothing forbids it ({told})");
        assert!(told.contains("PROBE-RAN"));
    }

    #[tokio::test]
    async fn delegation_check_is_disabled_together_with_delegate() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        with_policy(&mut state, "disabled_tools: [delegation_check]\n");
        let tc = ToolCall {
            id: Some("call-c".into()),
            name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "id": "1" }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        assert!(result.is_error);
        assert!(result.content["error"].as_str().unwrap_or_default().contains("disabled"));
    }

    /// The control: with no policy, or a policy that does not name `delegate`, the same
    /// call still works, so the check above is not passing because delegate is broken.
    #[tokio::test]
    async fn without_a_policy_or_with_another_tool_disabled_delegate_still_runs() {
        for yaml in [None, Some("disabled_tools: [web_crawl]\n"), Some("{}\n")] {
            let dir = tempfile::tempdir().unwrap();
            let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
            state.provider =
                Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
                    text: "done".into(),
                    is_finished: true,
                    ..Default::default()
                }]))) as Arc<Mutex<dyn TextGenerator>>;
            if let Some(y) = yaml {
                with_policy(&mut state, y);
            }
            let result = AcpServer::execute_special_tool(
                &state,
                &session.id,
                &None,
                &None,
                None,
                &delegate_call(None),
            )
            .await;
            assert!(
                !result.is_error,
                "policy {yaml:?}: delegate must still work: {:?}",
                result.content
            );
        }
    }

    #[tokio::test]
    async fn delegate_requires_a_non_empty_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "prompt": "   " }),
        };

        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;

        assert!(result.is_error, "an empty prompt must be a structured error");
        assert!(state.session_manager.list_delegations(&session.id).await.is_empty());
    }

    #[tokio::test]
    async fn delegate_with_unknown_provider_name_errors_without_starting_anything() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "prompt": "do something",
                "provider": "totally-not-configured-anywhere",
            }),
        };

        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;

        // `build_provider_config_for_named_provider` never fails purely on an
        // unrecognized *name* (it falls back to treating the name itself as
        // the provider type, exactly like process startup's own
        // `resolve_provider`) -- constructing an actual `DriftProvider` for
        // that fabricated type is what fails, since it has no known wire
        // format. Either way this must surface as a structured tool error,
        // not start a delegation.
        assert!(result.is_error, "an unresolvable provider must be a structured error");
        assert!(state.session_manager.list_delegations(&session.id).await.is_empty());
    }

    /// The actual bug this fixes: a delegation whose `provider` argument
    /// resolves to a DeepSeek-shaped provider type must use THAT
    /// provider's own `requires_reasoning_content` requirement (true, by
    /// `default_requires_reasoning_content`) for its own sub-session, even
    /// though the server's own startup default (from `MockProvider`/the
    /// test harness) is false. Before this fix, `SessionProviderOverride`
    /// carried no such field at all, so a delegation's sub-session always
    /// used the server's startup value regardless of which provider the
    /// delegation itself actually used -- corrupting that session's
    /// replayed history and failing later requests with an HTTP 400 (the
    /// real-world report this fix addresses: a server whose main provider
    /// did NOT require the field, delegating to one that did).
    #[tokio::test]
    async fn delegate_sub_session_uses_its_own_providers_requires_reasoning_content() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        assert!(
            !state.requires_reasoning_content_field,
            "sanity check: the server's own startup default must be false for this test to \
             mean anything"
        );
        // A named "deepseek" provider with a real (fake, but present)
        // api_key so `DriftProvider::new` can actually construct it --
        // `default_requires_reasoning_content` keys off the provider TYPE
        // (here also "deepseek", since `type` defaults to the provider key
        // name), not anything explicitly set on this entry.
        let config: crate::config::DriftConfig =
            serde_yaml::from_str("providers:\n  deepseek:\n    api_key: sk-test-fake\n").unwrap();
        state.config = std::sync::Arc::new(config);

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATE_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "prompt": "summarize the repo",
                "provider": "deepseek",
            }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        assert!(!result.is_error, "delegate must succeed: {:?}", result.content);
        let sub_session_id = result.content["sub_session_id"].as_str().unwrap().to_string();
        let sub_id = DriftSessionId(sub_session_id);

        assert!(
            AcpServer::effective_requires_reasoning_content(&state, &sub_id).await,
            "the delegation's sub-session must use its own deepseek provider's \
             requires_reasoning_content (true), not the server's startup default (false)"
        );
    }

    #[test]
    fn delegation_stagger_delay_increases_by_ordinal_and_caps() {
        assert_eq!(AcpServer::delegation_stagger_delay("1"), Duration::from_millis(0));
        assert_eq!(AcpServer::delegation_stagger_delay("2"), Duration::from_millis(300));
        assert_eq!(AcpServer::delegation_stagger_delay("3"), Duration::from_millis(600));
        // Capped at 2s regardless of how large the ordinal grows.
        assert_eq!(AcpServer::delegation_stagger_delay("100"), Duration::from_millis(2000));
    }

    #[test]
    fn delegation_stagger_delay_falls_back_to_zero_for_a_malformed_id() {
        assert_eq!(AcpServer::delegation_stagger_delay("not-a-number"), Duration::from_millis(0));
        assert_eq!(AcpServer::delegation_stagger_delay(""), Duration::from_millis(0));
    }

    // ========================================================================
    // delegation_check special-tool tests
    // ========================================================================

    #[tokio::test]
    async fn delegation_check_reports_status_and_queued_output_without_sending_anything() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;
        let allocated_id = state.session_manager.allocate_delegation_id(&session.id).await;
        let (deleg_id, _token, mut mailbox_rx, queue) = state
            .session_manager
            .register_delegation(
                &session.id,
                allocated_id,
                drift_core::SessionId("deleg-sub-1".to_string()),
                "summarize the repo".to_string(),
                None,
            )
            .await;
        drift_core::delegation::push_to_delegation_queue(&queue, "line one".to_string()).await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "id": deleg_id }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;

        assert!(!result.is_error, "delegation_check must succeed: {:?}", result.content);
        assert_eq!(result.content["id"], deleg_id);
        assert_eq!(result.content["sub_session_id"], "deleg-sub-1");
        assert_eq!(result.content["status"], "running");
        assert_eq!(result.content["queued_output"], serde_json::json!(["line one"]));
        assert!(result.content["message_sent"].is_null());

        // No message was given, so nothing must have been forwarded.
        assert!(mailbox_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn delegation_check_with_message_forwards_into_the_mailbox() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;
        let allocated_id = state.session_manager.allocate_delegation_id(&session.id).await;
        let (deleg_id, _token, mut mailbox_rx, _queue) = state
            .session_manager
            .register_delegation(
                &session.id,
                allocated_id,
                drift_core::SessionId("deleg-sub-1".to_string()),
                "task".to_string(),
                None,
            )
            .await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "id": deleg_id, "message": "please also check tests" }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;

        assert!(!result.is_error, "delegation_check must succeed: {:?}", result.content);
        assert_eq!(result.content["message_sent"], serde_json::json!(true));
        assert!(result.content["message_error"].is_null());

        let forwarded = mailbox_rx.try_recv().expect("message must be forwarded");
        match forwarded {
            aisdk::core::messages::Message::User(u) => {
                assert_eq!(u.content, "please also check tests");
            }
            other => panic!("expected a User message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn delegation_check_sending_to_a_finished_delegation_reports_the_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;
        let allocated_id = state.session_manager.allocate_delegation_id(&session.id).await;
        let (deleg_id, _token, mailbox_rx, _queue) = state
            .session_manager
            .register_delegation(
                &session.id,
                allocated_id,
                drift_core::SessionId("deleg-sub-1".to_string()),
                "task".to_string(),
                None,
            )
            .await;
        // Simulate the delegation's background loop having already exited:
        // dropping the receiver closes the channel from the send side's
        // perspective.
        drop(mailbox_rx);
        state
            .session_manager
            .complete_delegation(
                &session.id,
                &deleg_id,
                drift_core::BackgroundTaskStatus::Completed,
                Some("done".to_string()),
            )
            .await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "id": deleg_id, "message": "keep going" }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;

        assert!(!result.is_error, "checking a finished delegation is not itself an error");
        assert_eq!(result.content["status"], "completed");
        assert_eq!(result.content["message_sent"], serde_json::json!(false));
        assert!(
            result.content["message_error"].as_str().is_some(),
            "must explain why the message was not delivered: {:?}",
            result.content
        );
    }

    #[tokio::test]
    async fn delegation_check_requires_a_non_empty_id() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "id": "" }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        assert!(result.is_error, "an empty id must be a structured error");
    }

    #[tokio::test]
    async fn delegation_check_unknown_id_is_a_structured_error() {
        let dir = tempfile::tempdir().unwrap();
        let (state, session) = make_state_with_persisted_session(dir.path()).await;

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::DELEGATION_CHECK_TOOL_NAME.to_string(),
            arguments: serde_json::json!({ "id": "deleg-does-not-exist" }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        assert!(result.is_error, "an unknown delegation id must be a structured error");
    }

    // ========================================================================
    // web_crawl special-tool tests
    // ========================================================================

    #[tokio::test]
    async fn web_crawl_special_tool_returns_immediately_with_task_id_without_blocking() {
        // The whole point of making web_crawl a special tool: the call must
        // return right away with a task id (the crawl itself runs in a
        // detached background task), never blocking the turn on network I/O.
        // A start URL that resolves to a black-hole address (TEST-NET-1,
        // RFC 5737) means the background crawl itself will fail quickly too,
        // but critically the *call under test* must not wait for that.
        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::WEB_CRAWL_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "url": "http://192.0.2.1/",
                "destination": "/tmp/drift-web-crawl-test-dest"
            }),
        };
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
        let mut registry = ToolRegistry::new();
        registry.register(
            drift_tools::WEB_CRAWL_TOOL_NAME,
            drift_tools::tools::web::WebCrawlTool::new(true),
        );
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let state = ServerState {
            provider,
            tool_registry: Arc::new(registry),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let start = std::time::Instant::now();
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        let elapsed = start.elapsed();

        assert!(!result.is_error, "starting a crawl must succeed: {:?}", result.content);
        assert_eq!(result.content["status"], "started");
        assert!(
            result.content["task_id"].as_str().is_some(),
            "response must carry a task_id: {:?}",
            result.content
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "execute_special_tool must return immediately, took {elapsed:?}"
        );

        let tasks = session_manager.list_background_tasks(&session.id).await;
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].kind, "web_crawl");
    }

    /// Once a `web_crawl` background task completes (successfully or not)
    /// and its summary is silently appended to history, a follow-up turn
    /// must actually run -- mirroring the same requirement for `delegate`
    /// completions (see `delegate_completion_launches_a_followup_turn_on_the_parent_session`).
    /// A start URL resolving to a black-hole address (TEST-NET-1, RFC 5737)
    /// makes the crawl itself fail fast and deterministically, without any
    /// real network access; the mock provider's one queued response can
    /// only be consumed by the follow-up turn, not by the crawl itself
    /// (which never calls the LLM).
    #[tokio::test]
    async fn web_crawl_completion_launches_a_followup_turn() {
        let dir = tempfile::tempdir().unwrap();
        let (mut state, session) = make_state_with_persisted_session(dir.path()).await;
        state.provider =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![GenerateResponse {
                text: "followup after crawl".to_string(),
                is_finished: true,
                ..Default::default()
            }]))) as Arc<Mutex<dyn TextGenerator>>;
        let mut registry = ToolRegistry::new();
        registry.register(
            drift_tools::WEB_CRAWL_TOOL_NAME,
            drift_tools::tools::web::WebCrawlTool::new(true),
        );
        state.tool_registry = Arc::new(registry);

        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::WEB_CRAWL_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                // A closed local port refuses the connection immediately
                // (unlike a TEST-NET-1 black hole, which would silently
                // absorb packets for the crawl's full 30s connect timeout)
                // so the crawl fails fast and deterministically.
                "url": "http://127.0.0.1:1/",
                "destination": "/tmp/drift-web-crawl-followup-test-dest"
            }),
        };
        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;
        assert!(!result.is_error, "starting a crawl must succeed: {:?}", result.content);

        let mut saw_followup = false;
        for _ in 0..150 {
            let messages = state.session_manager.get_messages(&session.id).await.unwrap();
            if messages.iter().any(|m| match m {
                Message::Assistant(a) => matches!(
                    &a.content,
                    LanguageModelResponseContentType::Text(t) if t == "followup after crawl"
                ),
                _ => false,
            }) {
                saw_followup = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(
            saw_followup,
            "a follow-up turn must run on the session after a web_crawl completion's report \
             was appended"
        );
    }

    #[tokio::test]
    async fn schedule_wakeup_fires_and_injects_a_new_user_turn() {
        // The actual bug being fixed: without a real scheduler, the prompt
        // passed to schedule_wakeup is never delivered anywhere. This drives
        // the real background task (spawn_scheduled_wakeup) with a
        // millisecond-scale delay and asserts the prompt was injected as a
        // new user message and a fresh assistant turn ran automatically,
        // with no further external trigger.
        let responses = vec![ok_text("woke up and did the thing")];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let session_id = session.id.clone();
        session_manager
            .add_message(&session_id, Message::User("original prompt".into()))
            .await
            .unwrap();
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        // A millisecond-scale delay in place of the real [60, 86400]s range so
        // the test doesn't have to wait a full minute — parse_schedule_wakeup
        // itself is covered separately for the actual validated range.
        let wakeup = ScheduledWakeup {
            delay_seconds: 0.01,
            reason: "test".to_string(),
            prompt: "the scheduled wakeup prompt".to_string(),
            recurring: false,
            interval: WakeupInterval::Delay,
            shared_prompts: None,
        };
        AcpServer::spawn_scheduled_wakeup(state.clone(), session_id.clone(), wakeup, None);

        // Poll for the injected prompt to land, bounded so a regression (the
        // task never firing, or never injecting the message) fails the test
        // instead of hanging forever.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let user_texts = loop {
            let messages = session_manager.get_messages(&session_id).await.unwrap();
            let user_texts: Vec<String> = messages
                .iter()
                .filter_map(|m| match m {
                    Message::User(u) => Some(u.content.clone()),
                    _ => None,
                })
                .collect();
            if user_texts.iter().any(|t| t == "the scheduled wakeup prompt") {
                break user_texts;
            }
            if std::time::Instant::now() > deadline {
                panic!(
                    "scheduled wakeup did not inject its prompt within 5s; \
                     user messages so far: {user_texts:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(
            user_texts.iter().any(|t| t == "original prompt"),
            "prior conversation history must be preserved: {user_texts:?}"
        );
        // The wakeup turn finished; its cancel token must be deregistered.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while state.cancellations.lock().await.contains_key(&session_id.0) {
            assert!(
                std::time::Instant::now() < deadline,
                "wakeup turn must deregister its cancel token after finishing"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn scheduled_wakeup_turn_is_preemptible_via_cancel_token() {
        // The fix under test: a wakeup turn must register a cancel token so
        // an incoming session/prompt (or session/cancel) can abort it. The
        // provider never responds, simulating a turn stalled indefinitely
        // (e.g. an ask_user awaiting an answer that never comes); before the
        // fix, the turn guard stayed held forever and every later prompt for
        // the session queued behind it.
        struct NeverProvider;

        #[async_trait]
        impl TextGenerator for NeverProvider {
            async fn generate_text(
                &mut self,
                _messages: Messages,
            ) -> DriftProviderResult<GenerateResponse> {
                std::future::pending().await
            }
            async fn generate_text_with_tools(
                &mut self,
                _messages: Messages,
                _tools: Option<ToolList>,
            ) -> DriftProviderResult<GenerateResponse> {
                std::future::pending().await
            }
        }

        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(NeverProvider));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let session_id = session.id.clone();
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let wakeup = ScheduledWakeup {
            delay_seconds: 0.01,
            reason: "test".to_string(),
            prompt: "stalling wakeup prompt".to_string(),
            recurring: false,
            interval: WakeupInterval::Delay,
            shared_prompts: None,
        };
        AcpServer::spawn_scheduled_wakeup(state.clone(), session_id.clone(), wakeup, None);

        // Wait until the wakeup turn is in flight (its token registered).
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let token = loop {
            if let Some(t) = state.cancellations.lock().await.get(&session_id.0).cloned() {
                break t;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "wakeup turn must register a cancel token"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        // Preempt it, as handle_prompt_request (or handle_cancel) would.
        token.cancel();

        // The stalled turn must unwind: guard released (provable by locking
        // it ourselves) and token deregistered.
        let turn_lock = session_manager.turn_guard(&session_id).await;
        let guard = tokio::time::timeout(Duration::from_secs(5), turn_lock.lock())
            .await
            .expect("preempted wakeup turn must release the turn guard");
        drop(guard);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let entry = state.cancellations.lock().await.get(&session_id.0).cloned();
            match entry {
                // Deregistered, or already replaced by a hypothetical newer
                // turn's token (not this one) — both are correct end states.
                None => break,
                Some(t) if !t.same_token(&token) => break,
                Some(_) => {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "preempted wakeup turn must deregister its own token"
                    );
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    }

    #[tokio::test]
    async fn scheduled_wakeup_yields_to_a_pending_prompt_token() {
        // If a session/prompt has already registered its cancel token and is
        // waiting on the turn guard, a firing wakeup must NOT cancel it (the
        // prompt is fresh user engagement); the wakeup yields and drops its
        // own prompt instead.
        let responses = vec![ok_text("should never be needed")];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let session_id = session.id.clone();
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        // Simulate a pending session/prompt: token registered, guard free.
        let prompt_token = CancelToken::default();
        state.cancellations.lock().await.insert(session_id.0.clone(), prompt_token.clone());

        let wakeup = ScheduledWakeup {
            delay_seconds: 0.01,
            reason: "test".to_string(),
            prompt: "wakeup that must yield".to_string(),
            recurring: false,
            interval: WakeupInterval::Delay,
            shared_prompts: None,
        };
        AcpServer::spawn_scheduled_wakeup(state.clone(), session_id.clone(), wakeup, None);

        // Give the wakeup task ample time to fire and (incorrectly) act.
        tokio::time::sleep(Duration::from_millis(300)).await;

        assert!(!prompt_token.is_cancelled(), "wakeup must not cancel a pending prompt's token");
        let messages = session_manager.get_messages(&session_id).await.unwrap();
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content == "wakeup that must yield")),
            "yielding wakeup must not inject its prompt"
        );
        // The pending prompt's token must still be registered, untouched.
        let entry = state.cancellations.lock().await.get(&session_id.0).cloned();
        assert!(
            entry.is_some_and(|t| t.same_token(&prompt_token)),
            "pending prompt token must remain registered"
        );
    }

    #[tokio::test]
    async fn schedule_wakeup_special_tool_registers_a_cancellable_background_task() {
        // The feature under test: a scheduled wakeup must show up in `/task`
        // (same registry as web_crawl) and be cancellable via
        // `/task cancel <id>` — i.e. `cancel_background_task` must find a
        // Running entry whose token stops the pending wakeup.
        let tc = drift_provider::ToolCall {
            id: Some("call-1".into()),
            name: drift_tools::SCHEDULE_WAKEUP_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "delay_seconds": 3600.0,
                "reason": "poll the queue",
                "prompt": "check the queue again",
                "recurring": true
            }),
        };
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let result =
            AcpServer::execute_special_tool(&state, &session.id, &None, &None, None, &tc).await;

        assert!(!result.is_error, "scheduling must succeed: {:?}", result.content);
        let task_id = result.content["task_id"]
            .as_str()
            .expect("schedule_wakeup result must report its background task id")
            .to_string();

        let tasks = session_manager.list_background_tasks(&session.id).await;
        assert_eq!(tasks.len(), 1, "the wakeup must be listed as a background task");
        assert_eq!(tasks[0].id, task_id);
        assert_eq!(tasks[0].kind, "schedule_wakeup");
        assert_eq!(tasks[0].status, drift_core::BackgroundTaskStatus::Running);

        // `/task cancel <id>` must succeed against the registered wakeup.
        session_manager.cancel_background_task(&session.id, &task_id).await.unwrap();
        assert!(session_manager.list_background_tasks(&session.id).await.is_empty());
    }

    /// Builds a bare `ServerState` for the wakeup-dedup tests (long delays
    /// only, so nothing actually fires during the test).
    async fn wakeup_dedup_state() -> (ServerState, SessionManager, DriftSessionId) {
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id.clone();
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        (state, session_manager, sid)
    }

    fn wakeup_call(
        id: &str,
        delay: f64,
        prompt: &str,
        recurring: bool,
    ) -> drift_provider::ToolCall {
        drift_provider::ToolCall {
            id: Some(id.into()),
            name: drift_tools::SCHEDULE_WAKEUP_TOOL_NAME.to_string(),
            arguments: serde_json::json!({
                "delay_seconds": delay,
                "reason": "loop pacing",
                "prompt": prompt,
                "recurring": recurring
            }),
        }
    }

    #[tokio::test]
    async fn recurring_wakeups_with_the_same_interval_merge_into_one_chain() {
        // The bug this guards: a model re-calling schedule_wakeup every turn
        // stacked a new infinite chain each time, multiplying wakeups.
        let (state, session_manager, sid) = wakeup_dedup_state().await;

        let first = AcpServer::execute_special_tool(
            &state,
            &sid,
            &None,
            &None,
            None,
            &wakeup_call("c1", 900.0, "check the queue", true),
        )
        .await;
        assert!(!first.is_error);
        let task_id = first.content["task_id"].as_str().unwrap().to_string();
        assert!(first.content["merged_into_existing"].is_null(), "first call is not a merge");

        // Same interval, different prompt -> merges, no new task.
        let second = AcpServer::execute_special_tool(
            &state,
            &sid,
            &None,
            &None,
            None,
            &wakeup_call("c2", 900.0, "also check CI", true),
        )
        .await;
        assert!(!second.is_error);
        assert_eq!(second.content["merged_into_existing"], true);
        assert_eq!(second.content["task_id"], task_id, "merged into the same chain");
        assert_eq!(second.content["merged_prompt_count"], 2);

        let tasks = session_manager.list_background_tasks(&sid).await;
        assert_eq!(tasks.len(), 1, "only one chain must exist: {tasks:?}");

        // The union is what the chain will inject next.
        let active = state.active_wakeups.lock().await;
        let chain = &active.get(&sid.0).unwrap()[0];
        let prompts = chain.prompts.read().unwrap().clone();
        assert_eq!(prompts, vec!["check the queue".to_string(), "also check CI".to_string()]);
    }

    #[tokio::test]
    async fn merging_an_identical_prompt_does_not_duplicate_it() {
        let (state, _sm, sid) = wakeup_dedup_state().await;
        for id in ["c1", "c2", "c3"] {
            let r = AcpServer::execute_special_tool(
                &state,
                &sid,
                &None,
                &None,
                None,
                &wakeup_call(id, 900.0, "same prompt every turn", true),
            )
            .await;
            assert!(!r.is_error);
        }
        let active = state.active_wakeups.lock().await;
        let chain = &active.get(&sid.0).unwrap()[0];
        assert_eq!(
            chain.prompts.read().unwrap().len(),
            1,
            "an identical prompt must not be appended again"
        );
    }

    #[tokio::test]
    async fn different_intervals_and_one_shot_wakeups_are_not_merged() {
        let (state, session_manager, sid) = wakeup_dedup_state().await;
        // Recurring, 900s.
        let a = AcpServer::execute_special_tool(
            &state,
            &sid,
            &None,
            &None,
            None,
            &wakeup_call("c1", 900.0, "p1", true),
        )
        .await;
        // Recurring, different interval -> its own chain.
        let b = AcpServer::execute_special_tool(
            &state,
            &sid,
            &None,
            &None,
            None,
            &wakeup_call("c2", 1800.0, "p2", true),
        )
        .await;
        // One-shot at the same interval as `a` -> never merged (a one-shot
        // is a distinct, finite intent).
        let c = AcpServer::execute_special_tool(
            &state,
            &sid,
            &None,
            &None,
            None,
            &wakeup_call("c3", 900.0, "p3", false),
        )
        .await;

        for r in [&a, &b, &c] {
            assert!(!r.is_error);
            assert!(r.content["merged_into_existing"].is_null(), "no merge expected: {r:?}");
        }
        assert_eq!(
            session_manager.list_background_tasks(&sid).await.len(),
            3,
            "three independent tasks"
        );
        let active = state.active_wakeups.lock().await;
        assert_eq!(
            active.get(&sid.0).unwrap().len(),
            2,
            "only the two recurring chains are tracked for dedup"
        );
    }

    #[tokio::test]
    async fn a_cancelled_chain_is_not_merged_into() {
        let (state, session_manager, sid) = wakeup_dedup_state().await;
        let first = AcpServer::execute_special_tool(
            &state,
            &sid,
            &None,
            &None,
            None,
            &wakeup_call("c1", 900.0, "p1", true),
        )
        .await;
        let first_task = first.content["task_id"].as_str().unwrap().to_string();
        session_manager.cancel_background_task(&sid, &first_task).await.unwrap();

        // A new recurring call at the same interval must start a fresh chain
        // rather than merging into the dead one.
        let second = AcpServer::execute_special_tool(
            &state,
            &sid,
            &None,
            &None,
            None,
            &wakeup_call("c2", 900.0, "p2", true),
        )
        .await;
        assert!(
            second.content["merged_into_existing"].is_null(),
            "must not merge into a cancelled chain"
        );
        assert_ne!(second.content["task_id"].as_str().unwrap(), first_task);
    }

    #[test]
    fn same_wakeup_interval_tolerates_sub_second_drift() {
        assert!(same_wakeup_interval(900.0, 900.0));
        assert!(same_wakeup_interval(900.0, 900.4), "sub-second drift is the same interval");
        assert!(!same_wakeup_interval(900.0, 901.5));
        assert!(!same_wakeup_interval(900.0, 1800.0));
    }

    #[test]
    fn effective_prompt_joins_merged_prompts_and_falls_back_to_the_single_one() {
        let base = ScheduledWakeup {
            delay_seconds: 900.0,
            reason: "r".into(),
            prompt: "only".into(),
            recurring: true,
            interval: WakeupInterval::Delay,
            shared_prompts: None,
        };
        assert_eq!(base.effective_prompt(), "only", "no shared cell -> the single prompt");

        let merged = ScheduledWakeup {
            shared_prompts: Some(Arc::new(std::sync::RwLock::new(vec![
                "first".to_string(),
                "second".to_string(),
            ]))),
            ..base.clone()
        };
        assert_eq!(merged.effective_prompt(), "first\n\nsecond");

        let empty = ScheduledWakeup {
            shared_prompts: Some(Arc::new(std::sync::RwLock::new(Vec::new()))),
            ..base
        };
        assert_eq!(empty.effective_prompt(), "only", "empty cell falls back to the original");
    }

    #[tokio::test]
    async fn cancelled_wakeup_during_sleep_never_fires() {
        // Tripping the registration's cancel token while the wakeup is still
        // sleeping must drop it entirely: no prompt injection, no turn — and
        // for a recurring wakeup, no rescheduling either (the whole chain is
        // dead, which is the point of `/task cancel`).
        let responses = vec![ok_text("should never run")];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let session_id = session.id.clone();
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let (task_id, cancel_token, _progress) = session_manager
            .register_background_task(&session_id, "schedule_wakeup", "test wakeup".to_string())
            .await;
        let wakeup = ScheduledWakeup {
            delay_seconds: 0.05,
            reason: "test".to_string(),
            prompt: "cancelled wakeup prompt".to_string(),
            recurring: true,
            interval: WakeupInterval::Delay,
            shared_prompts: None,
        };
        AcpServer::spawn_scheduled_wakeup(
            state.clone(),
            session_id.clone(),
            wakeup,
            Some(WakeupTaskRegistration {
                task_id: task_id.clone(),
                cancel_token: cancel_token.clone(),
            }),
        );

        // Cancel before the first fire, then wait well past several
        // recurrence intervals: if cancellation were ignored, a recurring
        // 50ms chain would inject its prompt many times in 300ms.
        cancel_token.cancel();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let messages = session_manager.get_messages(&session_id).await.unwrap();
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content == "cancelled wakeup prompt")),
            "a wakeup cancelled while sleeping must never inject its prompt"
        );
    }

    #[tokio::test]
    async fn registered_wakeup_records_terminal_status_when_it_fires() {
        // A non-recurring registered wakeup that fires and runs its turn to
        // completion must record a terminal status on its /task entry (here
        // Failed: the test has no live ACP connection, so the result cannot
        // be delivered — the important part is that the entry leaves the
        // Running state instead of leaking forever).
        let responses = vec![ok_text("woke up")];
        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));
        let session_manager = make_session_manager();
        let session = session_manager.create_session("t".to_string()).await;
        let session_id = session.id.clone();
        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let (task_id, cancel_token, _progress) = session_manager
            .register_background_task(&session_id, "schedule_wakeup", "test wakeup".to_string())
            .await;
        let wakeup = ScheduledWakeup {
            delay_seconds: 0.01,
            reason: "test".to_string(),
            prompt: "one-shot wakeup prompt".to_string(),
            recurring: false,
            interval: WakeupInterval::Delay,
            shared_prompts: None,
        };
        AcpServer::spawn_scheduled_wakeup(
            state.clone(),
            session_id.clone(),
            wakeup,
            Some(WakeupTaskRegistration { task_id: task_id.clone(), cancel_token }),
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let tasks = session_manager.list_background_tasks(&session_id).await;
            let finished =
                tasks.iter().any(|t| t.status != drift_core::BackgroundTaskStatus::Running);
            if finished {
                let task = tasks.iter().find(|t| t.id == task_id).unwrap();
                assert_eq!(task.status, drift_core::BackgroundTaskStatus::Failed);
                assert!(
                    task.result_summary.as_deref().unwrap_or("").contains("disconnected"),
                    "summary must explain the dropped delivery: {:?}",
                    task.result_summary
                );
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "fired one-shot wakeup must record a terminal background-task status"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn loop_invokes_prompter_when_provider_returns_empty_tool_results() {
        // Reproduces the minimax/anthropic-compatible case: the provider returns
        // tool_calls with EMPTY tool_results, so run_tool_calling_loop must run
        // the ask flow (prompter invoked) instead of denying via execute_checked.
        use drift_provider::{GenerateResponse, ToolCall};

        let first = GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: "file_read".into(),
                arguments: json!({ "path": "/p/a.rs" }),
                id: Some("call-1".into()),
            }],
            tool_results: Vec::new(),
            is_finished: false,
            usage: None,
            reasoning_content: None,
            model_used: None,
        };
        let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };
        let mock = MockProvider::new(vec![first, final_resp]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        // ask_registry(): file_read requiring fs:read:<path>, strict empty policy.
        let registry = ask_registry();
        let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompter: Arc<dyn drift_tools::PermissionPrompter> = Arc::new(ScriptedPrompter {
            decision: drift_tools::PromptDecision::AllowOnce,
            asks: asks.clone(),
        });

        let state = ServerState {
            provider,
            tool_registry: registry,
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: crate::acp_permission::PermissionRuntime::new(
                crate::config::PermissionMode::Ask,
                drift_core::permissions::PermissionSet::new(),
            ),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        let session_id = DriftSessionId("ask-loop-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("read it".into()))
            .await
            .unwrap();

        let out = AcpServer::run_tool_calling_loop(
            state.clone(),
            &session_id,
            None,
            None,
            Some(prompter),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out, "done");
        assert_eq!(
            asks.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "prompter must be invoked for the fs:read gap"
        );
    }

    #[tokio::test]
    async fn loop_reuses_inline_result_for_mcp_tool_in_ask_mode() {
        // Reproduces the ask-mode MCP regression: an MCP tool
        // (`contexts__execute_tool`) lives only in the LLM tool list, never in
        // `state.tool_registry`. aisdk executes it inline and returns its
        // result in `tool_results`. In ask mode the loop must REUSE that inline
        // result, not re-run it through the registry (which yields
        // "Tool not found: contexts__execute_tool") and must NOT prompt for it
        // (it's not a permission gap).
        use drift_provider::{GenerateResponse, ToolCall, ToolResult};

        let mcp_output = json!({ "pages": ["about:blank"] });
        let first = GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: "contexts__execute_tool".into(),
                arguments: json!({ "server": "chrome", "tool": "list_pages" }),
                id: Some("mcp-1".into()),
            }],
            tool_results: vec![ToolResult {
                name: "contexts__execute_tool".into(),
                content: mcp_output.clone(),
                is_error: false,
                id: Some("mcp-1".into()),
            }],
            is_finished: false,
            usage: None,
            reasoning_content: None,
            model_used: None,
        };
        let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };
        let mock = MockProvider::new(vec![first, final_resp]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        // ask_registry() does NOT contain `contexts__execute_tool`, mirroring
        // production where MCP tools are absent from the built-in registry.
        let registry = ask_registry();
        let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompter: Arc<dyn drift_tools::PermissionPrompter> = Arc::new(ScriptedPrompter {
            decision: drift_tools::PromptDecision::RejectOnce(None),
            asks: asks.clone(),
        });

        let state = ServerState {
            provider,
            tool_registry: registry,
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: crate::acp_permission::PermissionRuntime::new(
                crate::config::PermissionMode::Ask,
                drift_core::permissions::PermissionSet::new(),
            ),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };
        let session_id = DriftSessionId("ask-mcp-reuse-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "t".to_string()).await;
        state
            .session_manager
            .add_message(&session_id, Message::User("list pages".into()))
            .await
            .unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SessionNotification>();
        let out = AcpServer::run_tool_calling_loop(
            state.clone(),
            &session_id,
            None,
            Some(tx),
            Some(prompter),
            None,
        )
        .await
        .unwrap();
        assert_eq!(out, "done");

        // The MCP tool is not a permission gap: the prompter must not be asked.
        assert_eq!(
            asks.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "an MCP tool must not trigger a permission prompt"
        );

        // The tool result fed back must be the reused inline output, not a
        // "Tool not found" registry error.
        let mut completed: Option<ToolCallUpdate> = None;
        while let Ok(n) = rx.try_recv() {
            if let SessionUpdate::ToolCallUpdate(u) = n.update {
                completed = Some(u);
            }
        }
        let completed = completed.expect("a tool_call_update notification must be emitted");
        assert_eq!(completed.tool_call_id.0.as_ref(), "mcp-1");
        assert_eq!(completed.fields.status, Some(ToolCallStatus::Completed));
        assert_eq!(completed.fields.raw_output, Some(mcp_output));
    }

    #[tokio::test]
    async fn workflow_agent_turn_invokes_prompter_for_permission_gap() {
        // Reproduces the live `drift acp` bug: when a "default" workflow is
        // loaded, prompts run through run_workflow -> execute_agent_turn, which
        // must run the ask flow (prompter invoked) for permission gaps instead
        // of denying via execute_checked ("not in allowed set").
        use drift_provider::{GenerateResponse, ToolCall};

        let first = GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: "file_read".into(),
                arguments: json!({ "path": "/p/a.rs" }),
                id: Some("call-1".into()),
            }],
            tool_results: Vec::new(),
            is_finished: false,
            usage: None,
            reasoning_content: None,
            model_used: None,
        };
        let final_resp = GenerateResponse {
            text: "workflow done".into(),
            is_finished: true,
            ..Default::default()
        };
        let mock = MockProvider::new(vec![first, final_resp]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let registry = ask_registry();
        let asks = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let prompter: Arc<dyn drift_tools::PermissionPrompter> = Arc::new(ScriptedPrompter {
            decision: drift_tools::PromptDecision::AllowOnce,
            asks: asks.clone(),
        });

        let state = ServerState {
            provider,
            tool_registry: registry,
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: make_session_manager(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: crate::acp_permission::PermissionRuntime::new(
                crate::config::PermissionMode::Ask,
                drift_core::permissions::PermissionSet::new(),
            ),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let yaml = r#"
name: ask_workflow_test
description: workflow that exercises the ask flow in an agent_turn step
globals:
  tools: [file_read]
  max_tool_iterations: 3
steps:
  - id: agent
    type: agent_turn
    config:
      tools: [file_read]
      max_tool_iterations: 3
    transitions:
      - condition: on_complete
        next: end
"#;
        state.session_manager.create_session_with_id("ask-workflow-test", "t".to_string()).await;
        let wf: WorkflowDefinition = WorkflowDefinition::from_yaml(yaml).unwrap();

        let result = AcpServer::run_workflow(state, "ask-workflow-test", &wf, Some(prompter)).await;

        assert!(result.is_ok(), "workflow should complete: {:?}", result.err());
        assert_eq!(
            asks.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "prompter must be invoked for the fs:read gap on the workflow path"
        );
    }

    #[tokio::test]
    async fn no_ask_resolution_preserves_existing_execution() {
        // ask = None must behave exactly like today (execute_checked, allow-all
        // because the registry has no policy configured -> here we set one).
        let mut registry = ToolRegistry::new();
        registry.register("file_read", AskFsReadTool);
        let mut perms = drift_core::permissions::PermissionSet::new();
        perms.allow("fs:read:*");
        registry.set_permissions(perms);
        let registry = std::sync::Arc::new(registry);

        let calls = vec![read_call()];
        let r =
            AcpServer::execute_tool_calls(&registry, &calls, None, SessionContext::test()).await;
        assert!(!r[0].is_error);
        assert_eq!(r[0].content, serde_json::json!("file-contents"));
    }

    #[test]
    fn parse_plan_op_add_and_close_and_list() {
        let add =
            AcpServer::parse_plan_op(&serde_json::json!({"op": "add", "content": "x"})).unwrap();
        assert!(matches!(add, drift_core::plan::PlanOp::Add { .. }));
        let close = AcpServer::parse_plan_op(&serde_json::json!({"op": "close", "id": 3})).unwrap();
        assert!(matches!(close, drift_core::plan::PlanOp::Close { id: 3 }));
        let list = AcpServer::parse_plan_op(&serde_json::json!({"op": "list"})).unwrap();
        assert!(matches!(list, drift_core::plan::PlanOp::List));
    }

    #[test]
    fn parse_plan_op_update_maps_status_enum() {
        let upd = AcpServer::parse_plan_op(
            &serde_json::json!({"op": "update", "id": 1, "status": "in_progress"}),
        )
        .unwrap();
        match upd {
            drift_core::plan::PlanOp::Update { id, status, .. } => {
                assert_eq!(id, 1);
                assert_eq!(status, Some(drift_core::plan::PlanItemStatus::InProgress));
            }
            _ => panic!("expected update"),
        }
    }

    #[test]
    fn parse_plan_op_rejects_unknown_op_and_missing_id() {
        assert!(AcpServer::parse_plan_op(&serde_json::json!({"op": "bogus"})).is_err());
        assert!(AcpServer::parse_plan_op(&serde_json::json!({"op": "close"})).is_err());
    }

    #[tokio::test]
    async fn nudge_enabled_reprompts_until_plan_closed() {
        use aisdk::core::messages::Message;
        use drift_provider::{GenerateResponse, ToolCall, ToolResult};
        // With `/nudge {plan-not-empty} ...` set, every no-tool-call turn is
        // nudged with the user's prompt — the loop keeps re-querying while
        // items remain open. Here three consecutive no-progress turns each get
        // the nudge, the fourth turn closes the item (progress), and the fifth
        // turn ends the turn because the condition no longer holds. This
        // proves nudging repeats (not once) and stops once the plan empties.
        let close = GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: drift_tools::PLAN_TOOL_NAME.into(),
                arguments: serde_json::json!({"op": "close", "id": 1}),
                id: Some("p1".into()),
            }],
            tool_results: vec![ToolResult {
                name: drift_tools::PLAN_TOOL_NAME.into(),
                content: serde_json::json!({ "note": "intercepted" }),
                is_error: false,
                id: Some("p1".into()),
            }],
            is_finished: false,
            reasoning_content: None,
            usage: None,
            model_used: None,
        };
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(ok_text("keep")));
        q.push_back(Ok(ok_text("keep")));
        q.push_back(Ok(ok_text("keep")));
        q.push_back(Ok(close));
        q.push_back(Ok(ok_text("done")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        session_manager
            .apply_plan_op(&sid, drift_core::plan::PlanOp::Add { content: "y".into(), order: None })
            .await
            .unwrap();
        session_manager
            .set_nudge(
                &sid,
                drift_core::NudgeConfig {
                    condition: drift_core::NudgeCondition::PlanNotEmpty,
                    prompt: "[custom-nudge] finish the plan".into(),
                    timeout_secs: None,
                },
            )
            .await;

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: false,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let out =
            AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
        // The turn ended only after the item was closed — on the "done" turn.
        assert_eq!(out, "done");

        // Three consecutive no-progress turns each got the configured prompt.
        let msgs = session_manager.get_messages(&sid).await.unwrap();
        let nudges = msgs
            .iter()
            .filter(|m| matches!(m, Message::User(u) if u.content.contains("[custom-nudge]")))
            .count();
        assert_eq!(nudges, 3, "expected a nudge on every stall, got {nudges}");

        // No open items remain — closing the item is what let the turn end.
        assert!(!session_manager.has_open_plan_items(&sid).await);
    }

    #[tokio::test]
    async fn no_nudge_configured_ends_turn_silently_with_open_plan() {
        // The old always-on behavior is gone: with no `/nudge` configured at
        // all, a no-tool-call turn with open plan items simply ends on the
        // first response instead of being auto-re-prompted.
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(ok_text("waiting for your confirmation")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        session_manager
            .apply_plan_op(&sid, drift_core::plan::PlanOp::Add { content: "y".into(), order: None })
            .await
            .unwrap();

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: false,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        // A single queued response and no panic: the turn ends immediately,
        // it never re-queries for a nudge that was never configured.
        let out =
            AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
        assert_eq!(out, "waiting for your confirmation");
        assert!(session_manager.has_open_plan_items(&sid).await);
    }

    #[tokio::test]
    async fn plan_not_empty_once_nudge_fires_once_then_ends_turn_with_open_plan() {
        use aisdk::core::messages::Message;
        // With `/nudge plan-not-empty-once` explicitly configured, a
        // no-tool-call turn with open plan items gets the built-in one-shot
        // continuation prompt, inviting the model to say so explicitly if
        // it's intentionally waiting on the user. If it repeats that it's
        // waiting, the turn ends normally on the second response — the
        // continuation fires at most once per turn, never twice.
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(ok_text("checking something")));
        q.push_back(Ok(ok_text("waiting for your confirmation")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        session_manager
            .apply_plan_op(&sid, drift_core::plan::PlanOp::Add { content: "y".into(), order: None })
            .await
            .unwrap();
        session_manager
            .set_nudge(
                &sid,
                drift_core::NudgeConfig {
                    condition: drift_core::NudgeCondition::PlanNotEmptyOnce,
                    prompt: DEFAULT_PLAN_CONTINUATION_PROMPT.to_string(),
                    timeout_secs: None,
                },
            )
            .await;

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: false,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        // The second queued response ends the turn; if drift nudged more than
        // once, the loop would re-query an empty queue and panic/err instead.
        let out =
            AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
        assert_eq!(out, "waiting for your confirmation");

        // The plan is untouched and still open, and exactly one auto-injected
        // continuation prompt was sent — not zero (silent stop), not repeated
        // (which would ignore the model's second "waiting" response).
        assert!(session_manager.has_open_plan_items(&sid).await);
        let msgs = session_manager.get_messages(&sid).await.unwrap();
        let continuations = msgs
            .iter()
            .filter(
                |m| matches!(m, Message::User(u) if u.content == DEFAULT_PLAN_CONTINUATION_PROMPT),
            )
            .count();
        assert_eq!(continuations, 1, "expected exactly one default continuation, got {msgs:?}");
    }

    #[test]
    fn rate_limit_backoff_is_base2_capped_at_4s() {
        assert_eq!(rate_limit_backoff(1), Duration::from_secs(1));
        assert_eq!(rate_limit_backoff(2), Duration::from_secs(2));
        assert_eq!(rate_limit_backoff(3), Duration::from_secs(4));
        assert_eq!(rate_limit_backoff(4), Duration::from_secs(4));
        assert_eq!(rate_limit_backoff(100), Duration::from_secs(4));
    }

    #[test]
    fn transient_backoff_is_base2_capped_at_1s() {
        assert_eq!(transient_backoff(1), Duration::from_millis(250));
        assert_eq!(transient_backoff(2), Duration::from_millis(500));
        assert_eq!(transient_backoff(3), Duration::from_millis(1000));
        assert_eq!(transient_backoff(4), Duration::from_millis(1000));
        assert_eq!(transient_backoff(100), Duration::from_millis(1000));
    }

    #[tokio::test]
    async fn transient_provider_failure_is_retried_and_the_turn_recovers() {
        // The reported bug: a bodyless mid-stream 400 ended the turn and the
        // user had to type "continue". It must now be retried automatically
        // with the identical history, and the turn completes normally.
        let transient = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "streaming failed: Invalid status code: 400 Bad Request".to_string(),
            status_code: Some(reqwest::StatusCode::BAD_REQUEST),
        });
        let provider = QueueProvider {
            results: std::sync::Mutex::new(
                vec![Err(transient), Ok(text_only_response("recovered without user intervention"))]
                    .into(),
            ),
        };
        let state = make_state_with_parts(
            Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>,
            Arc::new(ToolRegistry::new()),
            Arc::new(McpClientManager::new()),
        );
        let sid = session_with_user_message(&state, "transient-retry").await;

        let out = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None)
            .await
            .expect("transient failure must be retried, not surfaced");
        assert_eq!(out, "recovered without user intervention");
    }

    #[tokio::test]
    async fn exhausted_transient_retries_surface_with_retry_context() {
        // Regression: a ChatGPT/OpenAI-backend request that fails
        // identically on every attempt (e.g. an expired/invalidated
        // credential returning a bodyless mid-stream rejection each time)
        // previously surfaced as a bare, context-free error after silently
        // burning all `MAX_TRANSIENT_RETRIES` attempts -- indistinguishable
        // from a single one-off failure. It must now say retries were
        // exhausted and hint at a persistent (not transient) cause.
        let identical_failure = || {
            DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
                details: "streaming failed: Invalid status code: 400 Bad Request".to_string(),
                status_code: Some(reqwest::StatusCode::BAD_REQUEST),
            })
        };
        let provider = QueueProvider {
            results: std::sync::Mutex::new(
                vec![
                    Err(identical_failure()),
                    Err(identical_failure()),
                    Err(identical_failure()),
                    Err(identical_failure()),
                ]
                .into(),
            ),
        };
        let state = make_state_with_parts(
            Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>,
            Arc::new(ToolRegistry::new()),
            Arc::new(McpClientManager::new()),
        );
        let sid = session_with_user_message(&state, "exhausted-transient-retries").await;

        let err = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None)
            .await
            .expect_err("every attempt failed identically; must surface, not loop forever");
        let msg = err.to_string();
        assert!(msg.contains("all 4 attempts"), "got: {msg}");
        assert!(msg.contains("persistent"), "got: {msg}");
    }

    #[tokio::test]
    async fn a_permanent_provider_error_is_not_retried() {
        // A plain (non-streaming) 400 is the malformed-request signal: it
        // must surface immediately rather than burning retries.
        let permanent = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "invalid tool schema".to_string(),
            status_code: Some(reqwest::StatusCode::BAD_REQUEST),
        });
        let provider = QueueProvider {
            results: std::sync::Mutex::new(
                vec![Err(permanent), Ok(text_only_response("should never be reached"))].into(),
            ),
        };
        let state = make_state_with_parts(
            Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>,
            Arc::new(ToolRegistry::new()),
            Arc::new(McpClientManager::new()),
        );
        let sid = session_with_user_message(&state, "permanent-no-retry").await;

        let err = AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None)
            .await
            .expect_err("a permanent 400 must not be retried");
        assert!(err.to_string().contains("invalid tool schema"), "got: {err}");
    }

    #[tokio::test]
    async fn http_429_response_maps_to_structured_rate_limit_error() {
        // A real HTTP 429 from an anthropic-compatible endpoint surfaces as a
        // structured error carrying the status code — detected by status, not
        // by parsing the body text.
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/messages"))
            .respond_with(
                ResponseTemplate::new(429).set_body_string(
                    r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#,
                ),
            )
            .mount(&mock_server)
            .await;

        let config = DriftProviderConfig::new("anthropic-compatible", "test-model")
            .with_api_key("test-key")
            .with_base_url(mock_server.uri());
        let mut provider = DriftProvider::new(config).unwrap();

        let err = provider
            .generate_text_with_tools(vec![aisdk::core::messages::Message::User("hi".into())], None)
            .await
            .unwrap_err();
        assert_eq!(
            drift_provider::http_status(&err),
            Some(reqwest::StatusCode::TOO_MANY_REQUESTS),
            "expected structured 429, got: {err}"
        );
        assert!(drift_provider::is_rate_limited(&err));
    }

    #[tokio::test]
    async fn rate_limit_notice_always_shown_and_no_retry_without_nudge() {
        use aisdk::core::messages::Message;
        // An HTTP 429 always emits a client-visible notice with the model and
        // provider detail — even with no `{429}` nudge configured. Without the
        // nudge the turn still fails as before: no automatic retry.
        let mut q = std::collections::VecDeque::new();
        q.push_back(Err(rate_limit_err()));
        // A (wrong) auto-retry would consume this sentinel instead of failing.
        q.push_back(Ok(ok_text("must never be reached")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: false,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: Arc::new(tokio::sync::RwLock::new("kimi-k2".to_string())),
            api_key_suffix: Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let res = AcpServer::run_tool_calling_loop(state, &sid, None, Some(tx), None, None).await;
        let err = res.expect_err("a 429 without a {429} nudge must fail the turn");
        assert!(err.to_string().contains("429"), "error must carry the 429 detail: {err}");

        // The notice names the model and includes the provider's message.
        let thoughts = drain_thought_texts(&mut rx);
        assert!(
            thoughts.iter().any(|t| t.contains("429")
                && t.contains("kimi-k2")
                && t.contains("rate limit exceeded, please slow down")),
            "expected a 429 notice with model and detail, got {thoughts:?}"
        );

        // No prompt was auto-injected behind the user's back.
        let msgs = session_manager.get_messages(&sid).await.unwrap();
        assert!(
            !msgs.iter().any(|m| matches!(m, Message::User(_))),
            "no auto-injected user message expected, got {msgs:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_nudge_retries_with_exponential_backoff() {
        use aisdk::core::messages::Message;
        // With `/nudge {429} ...` set, four consecutive 429s back off 1s, 2s,
        // 4s, 4s (base 2, capped at 4s), each retry re-sending the configured
        // prompt, and the fifth attempt succeeds. Every 429 also emits the
        // always-on notice.
        let mut q = std::collections::VecDeque::new();
        for _ in 0..4 {
            q.push_back(Err(rate_limit_err()));
        }
        q.push_back(Ok(ok_text("done")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        session_manager
            .set_nudge(
                &sid,
                drift_core::NudgeConfig {
                    condition: drift_core::NudgeCondition::RateLimited,
                    prompt: "[429-nudge] retry now".into(),
                    timeout_secs: None,
                },
            )
            .await;

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: false,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let started = tokio::time::Instant::now();
        let out = AcpServer::run_tool_calling_loop(state, &sid, None, Some(tx), None, None)
            .await
            .unwrap();
        assert_eq!(out, "done");

        // 1 + 2 + 4 + 4 seconds of (virtual, auto-advanced) backoff.
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_secs(11) && waited < Duration::from_secs(12),
            "expected ~11s of backoff, waited {waited:?}"
        );

        // Each retry re-sent the configured prompt and emitted a notice.
        let msgs = session_manager.get_messages(&sid).await.unwrap();
        let nudges = msgs
            .iter()
            .filter(|m| matches!(m, Message::User(u) if u.content.contains("[429-nudge]")))
            .count();
        assert_eq!(nudges, 4, "expected a nudge per 429, got {nudges}");
        let notices = drain_thought_texts(&mut rx).iter().filter(|t| t.contains("429")).count();
        assert_eq!(notices, 4, "expected a notice per 429, got {notices}");
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_counter_resets_after_successful_generation() {
        // A completed generation between two 429s resets the backoff: both
        // waits are 1s (total 2s), not 1s + 2s. The mid-turn success is a plan
        // `close` call, which keeps the same turn running.
        let close = GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: drift_tools::PLAN_TOOL_NAME.into(),
                arguments: serde_json::json!({"op": "close", "id": 1}),
                id: Some("p1".into()),
            }],
            tool_results: vec![ToolResult {
                name: drift_tools::PLAN_TOOL_NAME.into(),
                content: serde_json::json!({ "note": "intercepted" }),
                is_error: false,
                id: Some("p1".into()),
            }],
            is_finished: false,
            reasoning_content: None,
            usage: None,
            model_used: None,
        };
        let mut q = std::collections::VecDeque::new();
        q.push_back(Err(rate_limit_err()));
        q.push_back(Ok(close));
        q.push_back(Err(rate_limit_err()));
        q.push_back(Ok(ok_text("done")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        session_manager
            .apply_plan_op(&sid, drift_core::plan::PlanOp::Add { content: "y".into(), order: None })
            .await
            .unwrap();
        session_manager
            .set_nudge(
                &sid,
                drift_core::NudgeConfig {
                    condition: drift_core::NudgeCondition::RateLimited,
                    prompt: "[429-nudge] retry now".into(),
                    timeout_secs: None,
                },
            )
            .await;

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: false,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let started = tokio::time::Instant::now();
        let out =
            AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
        assert_eq!(out, "done");

        // Reset counter ⇒ 1s + 1s. Without the reset this would be 1s + 2s.
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_secs(2) && waited < Duration::from_secs(3),
            "expected ~2s of backoff (counter reset), waited {waited:?}"
        );
    }

    /// A `plan` close call plus its pre-executed placeholder result, closing
    /// item 1 so the plan-not-empty condition stops holding.
    fn plan_close_response() -> GenerateResponse {
        GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: drift_tools::PLAN_TOOL_NAME.into(),
                arguments: serde_json::json!({"op": "close", "id": 1}),
                id: Some("p1".into()),
            }],
            tool_results: vec![ToolResult {
                name: drift_tools::PLAN_TOOL_NAME.into(),
                content: serde_json::json!({ "note": "intercepted" }),
                is_error: false,
                id: Some("p1".into()),
            }],
            is_finished: false,
            reasoning_content: None,
            usage: None,
            model_used: None,
        }
    }

    /// ServerState wired to the given provider, no turn timeout, compaction off.
    fn nudge_test_state(
        provider: std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
        session_manager: &SessionManager,
    ) -> ServerState {
        ServerState {
            provider,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig {
                enabled: false,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn plan_nudge_timeout_cancels_silent_generation_and_reprompts() {
        use aisdk::core::messages::Message;
        // With `/nudge plan-not-empty:60 ...` set and the plan open, a
        // generation that stays silent past 60s (virtual time) is cancelled and
        // the configured prompt is sent as a fresh request — the loop never
        // waits out the hung call. The re-query then closes the plan and ends.
        let mut q = std::collections::VecDeque::new();
        q.push_back((Duration::from_secs(3600), Ok(ok_text("hung — must be cancelled"))));
        q.push_back((Duration::ZERO, Ok(plan_close_response())));
        q.push_back((Duration::ZERO, Ok(ok_text("done"))));
        let provider = DelayedQueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        session_manager
            .apply_plan_op(&sid, drift_core::plan::PlanOp::Add { content: "y".into(), order: None })
            .await
            .unwrap();
        session_manager
            .set_nudge(
                &sid,
                drift_core::NudgeConfig {
                    condition: drift_core::NudgeCondition::PlanNotEmpty,
                    prompt: "[timeout-nudge] still working?".into(),
                    timeout_secs: Some(60),
                },
            )
            .await;

        let state = nudge_test_state(
            std::sync::Arc::new(tokio::sync::Mutex::new(provider)),
            &session_manager,
        );

        let started = tokio::time::Instant::now();
        let out =
            AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
        assert_eq!(out, "done");

        // The hung call was cut at the 60s window, not awaited for 3600s.
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_secs(60) && waited < Duration::from_secs(120),
            "expected the 60s window to cut the hung call, waited {waited:?}"
        );

        // Exactly one cancellation happened, injecting the configured prompt.
        let msgs = session_manager.get_messages(&sid).await.unwrap();
        let nudges = msgs
            .iter()
            .filter(|m| matches!(m, Message::User(u) if u.content.contains("[timeout-nudge]")))
            .count();
        assert_eq!(nudges, 1, "expected one timeout nudge, got {nudges}");
        assert!(!session_manager.has_open_plan_items(&sid).await);
    }

    #[tokio::test(start_paused = true)]
    async fn plan_nudge_without_timeout_does_not_cancel_slow_generation() {
        use aisdk::core::messages::Message;
        // The suffix-less `/nudge plan-not-empty ...` keeps its original
        // semantics: no per-request window, so even a very slow generation is
        // awaited to completion rather than cancelled.
        let mut q = std::collections::VecDeque::new();
        q.push_back((Duration::from_secs(7200), Ok(plan_close_response())));
        q.push_back((Duration::ZERO, Ok(ok_text("done"))));
        let provider = DelayedQueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        session_manager
            .apply_plan_op(&sid, drift_core::plan::PlanOp::Add { content: "y".into(), order: None })
            .await
            .unwrap();
        session_manager
            .set_nudge(
                &sid,
                drift_core::NudgeConfig {
                    condition: drift_core::NudgeCondition::PlanNotEmpty,
                    prompt: "[stall-nudge] keep going".into(),
                    timeout_secs: None,
                },
            )
            .await;

        let state = nudge_test_state(
            std::sync::Arc::new(tokio::sync::Mutex::new(provider)),
            &session_manager,
        );

        let started = tokio::time::Instant::now();
        let out =
            AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
        assert_eq!(out, "done");

        // The slow call ran to completion — nothing cut it short.
        let waited = started.elapsed();
        assert!(
            waited >= Duration::from_secs(7200),
            "expected the slow call to be awaited in full, waited {waited:?}"
        );

        // And no prompt was injected: the turn never stalled or timed out.
        let msgs = session_manager.get_messages(&sid).await.unwrap();
        assert!(
            !msgs.iter().any(|m| matches!(m, Message::User(_))),
            "no auto-injected user message expected, got {msgs:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn plan_and_rate_limit_nudges_coexist_independently() {
        use aisdk::core::messages::Message;
        // One session holds both nudges at once: a 429 triggers the rate-limit
        // nudge (backoff + its prompt), and a later no-tool-call stall with the
        // plan still open triggers the plan-not-empty nudge — each firing with
        // its own prompt, neither clobbering the other.
        let mut q = std::collections::VecDeque::new();
        q.push_back(Err(rate_limit_err()));
        q.push_back(Ok(ok_text("stalling with the plan open")));
        q.push_back(Ok(plan_close_response()));
        q.push_back(Ok(ok_text("done")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        session_manager
            .apply_plan_op(&sid, drift_core::plan::PlanOp::Add { content: "y".into(), order: None })
            .await
            .unwrap();
        session_manager
            .set_nudge(
                &sid,
                drift_core::NudgeConfig {
                    condition: drift_core::NudgeCondition::PlanNotEmpty,
                    prompt: "[plan-nudge] finish the plan".into(),
                    timeout_secs: None,
                },
            )
            .await;
        session_manager
            .set_nudge(
                &sid,
                drift_core::NudgeConfig {
                    condition: drift_core::NudgeCondition::RateLimited,
                    prompt: "[429-nudge] retry now".into(),
                    timeout_secs: None,
                },
            )
            .await;

        let state = nudge_test_state(
            std::sync::Arc::new(tokio::sync::Mutex::new(provider)),
            &session_manager,
        );

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let out = AcpServer::run_tool_calling_loop(state, &sid, None, Some(tx), None, None)
            .await
            .unwrap();
        assert_eq!(out, "done");

        // Each condition fired exactly once, with its own prompt.
        let msgs = session_manager.get_messages(&sid).await.unwrap();
        let count = |needle: &str| {
            msgs.iter()
                .filter(|m| matches!(m, Message::User(u) if u.content.contains(needle)))
                .count()
        };
        assert_eq!(count("[429-nudge]"), 1, "expected one 429 nudge");
        assert_eq!(count("[plan-nudge]"), 1, "expected one plan nudge");

        // The 429 notice was still emitted alongside the coexisting configs.
        let notices = drain_thought_texts(&mut rx).iter().filter(|t| t.contains("429")).count();
        assert_eq!(notices, 1, "expected one 429 notice, got {notices}");
    }

    #[tokio::test]
    async fn plan_tool_call_is_intercepted_and_persisted() {
        use drift_provider::{GenerateResponse, ToolCall, ToolResult};

        // Turn 1: provider returns a `plan` tool call with op=add, content="do X"
        // along with a pre-executed placeholder result (simulating aisdk behavior).
        let first = GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: drift_tools::PLAN_TOOL_NAME.into(),
                arguments: serde_json::json!({"op": "add", "content": "do X"}),
                id: Some("p1".into()),
            }],
            tool_results: vec![ToolResult {
                name: drift_tools::PLAN_TOOL_NAME.into(),
                content: serde_json::json!({ "note": "intercepted" }),
                is_error: false,
                id: Some("p1".into()),
            }],
            is_finished: false,
            reasoning_content: None,
            usage: None,
            model_used: None,
        };
        // Turn 2: close the item (id 1) so no open items remain. This keeps
        // the test focused on interception + persistence.
        let close = GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: drift_tools::PLAN_TOOL_NAME.into(),
                arguments: serde_json::json!({"op": "close", "id": 1}),
                id: Some("p2".into()),
            }],
            tool_results: vec![ToolResult {
                name: drift_tools::PLAN_TOOL_NAME.into(),
                content: serde_json::json!({ "note": "intercepted" }),
                is_error: false,
                id: Some("p2".into()),
            }],
            is_finished: false,
            reasoning_content: None,
            usage: None,
            model_used: None,
        };
        // Turn 3: no tool calls -> text "done", turn ends (no open items).
        let final_resp = GenerateResponse { text: "done".into(), ..Default::default() };

        let mock = MockProvider::new(vec![first, close, final_resp]);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let session_manager = make_session_manager();
        let session_id = DriftSessionId("plan-intercept-test".to_string());
        session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;
        session_manager
            .add_message(&session_id, Message::User("plan something".into()))
            .await
            .unwrap();

        let state = ServerState {
            provider,
            tool_registry: Arc::new(ToolRegistry::new()),
            mcp_client_manager: Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: make_acp_binding(),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            compaction: CompactionConfig::default(),
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let out =
            AcpServer::run_tool_calling_loop(state.clone(), &session_id, None, None, None, None)
                .await
                .unwrap();
        assert_eq!(out, "done");
        let plan = state.session_manager.get_plan(&session_id).await.unwrap();
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].content, "do X");
    }

    #[tokio::test]
    async fn plan_special_tool_add_update_close_return_only_the_affected_item() {
        let state = make_state_with_parts(
            empty_mock_provider(),
            Arc::new(ToolRegistry::new()),
            Arc::new(McpClientManager::new()),
        );
        let session_id = DriftSessionId("plan-item-shape-test".to_string());
        state.session_manager.create_session_with_id(&session_id.0, "test".to_string()).await;

        let add_call = ToolCall {
            name: drift_tools::PLAN_TOOL_NAME.into(),
            arguments: json!({"op": "add", "content": "first task"}),
            id: Some("p1".into()),
        };
        let add_result =
            AcpServer::execute_special_tool(&state, &session_id, &None, &None, None, &add_call)
                .await;
        assert!(!add_result.is_error);
        let obj = add_result.content.as_object().expect("object content");
        assert!(obj.contains_key("item"), "add must return {{item}}, got: {:?}", obj);
        assert!(!obj.contains_key("plan"), "add must not return the full plan: {:?}", obj);
        let item = &obj["item"];
        assert_eq!(item["content"], "first task");
        assert_eq!(item["id"], 1);
        assert_eq!(item["status"], "open");

        let update_call = ToolCall {
            name: drift_tools::PLAN_TOOL_NAME.into(),
            arguments: json!({"op": "update", "id": 1, "status": "in_progress"}),
            id: Some("p2".into()),
        };
        let update_result =
            AcpServer::execute_special_tool(&state, &session_id, &None, &None, None, &update_call)
                .await;
        assert!(!update_result.is_error);
        let obj = update_result.content.as_object().expect("object content");
        assert!(obj.contains_key("item"), "update must return {{item}}, got: {:?}", obj);
        assert_eq!(obj["item"]["content"], "first task", "content survives an unrelated update");
        assert_eq!(obj["item"]["status"], "in_progress");

        let close_call = ToolCall {
            name: drift_tools::PLAN_TOOL_NAME.into(),
            arguments: json!({"op": "close", "id": 1}),
            id: Some("p3".into()),
        };
        let close_result =
            AcpServer::execute_special_tool(&state, &session_id, &None, &None, None, &close_call)
                .await;
        assert!(!close_result.is_error);
        let obj = close_result.content.as_object().expect("object content");
        assert!(obj.contains_key("item"), "close must return {{item}}, got: {:?}", obj);
        assert_eq!(
            obj["item"]["content"], "first task",
            "close must echo the item's title/content"
        );
        assert_eq!(obj["item"]["status"], "closed");

        // `list` remains a genuine read of everything.
        let list_call = ToolCall {
            name: drift_tools::PLAN_TOOL_NAME.into(),
            arguments: json!({"op": "list"}),
            id: Some("p4".into()),
        };
        let list_result =
            AcpServer::execute_special_tool(&state, &session_id, &None, &None, None, &list_call)
                .await;
        assert!(!list_result.is_error);
        let obj = list_result.content.as_object().expect("object content");
        assert!(obj.contains_key("plan"), "list must return {{plan}}, got: {:?}", obj);
        assert!(!obj.contains_key("item"), "list must not return a single item: {:?}", obj);
        assert_eq!(obj["plan"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn compact_tool_call_is_intercepted_and_summarizes() {
        use aisdk::core::messages::{AssistantMessage, Message, SystemMessage, UserMessage};
        use drift_core::compaction::COMPACTION_MARKER;
        use drift_provider::{GenerateResponse, ToolCall, ToolResult};

        // Queue (popped in order across with_tools + generate_text):
        //   1. turn returns a `compact` tool call (+ aisdk placeholder result),
        //   2. summarization call inside compact_once,
        //   3. final turn returns text "done".
        let mut q = std::collections::VecDeque::new();
        q.push_back(Ok(GenerateResponse {
            text: String::new(),
            tool_calls: vec![ToolCall {
                name: drift_tools::COMPACT_TOOL_NAME.into(),
                arguments: serde_json::json!({}),
                id: Some("c1".into()),
            }],
            tool_results: vec![ToolResult {
                name: drift_tools::COMPACT_TOOL_NAME.into(),
                content: serde_json::json!({ "note": "intercepted" }),
                is_error: false,
                id: Some("c1".into()),
            }],
            is_finished: false,
            reasoning_content: None,
            usage: None,
            model_used: None,
        }));
        q.push_back(Ok(ok_text("SUMMARY OF EARLIER MESSAGES")));
        q.push_back(Ok(ok_text("done")));
        let provider = QueueProvider { results: std::sync::Mutex::new(q) };

        let session_manager = SessionManager::new();
        let session = session_manager.create_session("t".to_string()).await;
        let sid = session.id;
        for m in [
            Message::System(SystemMessage::new("sys")),
            Message::User(UserMessage::new("u1")),
            Message::Assistant(AssistantMessage::from("a1".to_string())),
            Message::User(UserMessage::new("u2")),
            Message::Assistant(AssistantMessage::from("a2".to_string())),
            Message::User(UserMessage::new("u3")),
        ] {
            session_manager.add_message(&sid, m).await.unwrap();
        }

        let state = ServerState {
            provider: std::sync::Arc::new(tokio::sync::Mutex::new(provider))
                as std::sync::Arc<tokio::sync::Mutex<dyn TextGenerator>>,
            tool_registry: std::sync::Arc::new(ToolRegistry::new()),
            mcp_client_manager: std::sync::Arc::new(McpClientManager::new()),
            session_manager: session_manager.clone(),
            acp_binding: AcpBinding::with_shared(std::sync::Arc::new(session_manager.clone())),
            workflow_definition: None,
            preload_session_id: None,
            stream: false,
            // Compaction config is irrelevant to the tool's availability, but
            // `keep_recent_messages` bounds how much the tool keeps verbatim.
            compaction: CompactionConfig {
                enabled: false,
                keep_recent_messages: 2,
                max_rounds: 2,
                ..Default::default()
            },
            context_window: 0,
            cancellations: Default::default(),
            connections: Default::default(),
            turn_timeout: None,
            model: std::sync::Arc::new(tokio::sync::RwLock::new(String::new())),
            api_key_suffix: std::sync::Arc::new(tokio::sync::RwLock::new(None)),
            permissions: Default::default(),
            system_prompt: String::new(),
            memory: MemoryBinding::empty(),
            tool_result_max_inline_bytes: crate::config::DEFAULT_TOOL_RESULT_MAX_INLINE_BYTES,
            hooks: Default::default(),
            requires_reasoning_content_field: false,
            default_tool_timeout: Duration::from_secs(30),
            client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
            client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
            active_wakeups: Default::default(),
            provider_overrides: Default::default(),
            config: std::sync::Arc::new(crate::config::DriftConfig::default()),
        };

        let out =
            AcpServer::run_tool_calling_loop(state, &sid, None, None, None, None).await.unwrap();
        assert_eq!(out, "done");

        let after = session_manager.get_messages(&sid).await.unwrap();
        // The LLM-invoked compaction persisted a detectable summary...
        assert!(
            after
                .iter()
                .any(|m| matches!(m, Message::User(u) if u.content.starts_with(COMPACTION_MARKER))),
            "a detectable summary message must be present after the compact tool ran"
        );
        // ...and dropped the summarized originals.
        let originals_gone = !after
            .iter()
            .any(|m| matches!(m, Message::User(u) if u.content == "u1" || u.content == "u2"));
        assert!(originals_gone, "summarized originals must be dropped from history");
    }
}
