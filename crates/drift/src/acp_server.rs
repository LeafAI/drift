//! ACP Server - Agent Client Protocol Server Implementation
//!
//! Implements the ACP server wiring layer for the Drift AI agent framework,
//! handling stdio transport, prompt requests, and MCP tool registration.

mod background;
mod cancel;
mod client_tools;
mod compaction;
mod connections;
mod delegation;
mod history;
mod hooks;
mod initialize;
mod mcp_config;
mod messages;
mod prompt;
mod prompt_content;
mod prompt_reports;
mod prompters;
mod provider_calls;
mod queue;
mod session_config;
mod session_list;
mod sessions;
mod special_tools;
mod spill;
mod system_prompt;
mod tool_catalog;
mod tool_execution;
mod tool_updates;
mod transport;
mod turn;
mod wakeups;
mod workflow;

use background::*;
pub(crate) use cancel::*;
pub(crate) use connections::*;
pub(crate) use hooks::*;
#[cfg(test)]
use mcp_config::*;
pub(crate) use prompt_content::*;
pub(crate) use provider_calls::*;
use sessions::*;
pub(crate) use spill::*;
pub(crate) use system_prompt::*;
pub(crate) use tool_updates::*;
pub(crate) use turn::*;
pub(crate) use wakeups::*;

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

pub(crate) const SESSION_ATTACH_METHOD: &str = "_cc.leafai/session/attach";

pub(crate) const SESSION_DETACH_METHOD: &str = "_cc.leafai/session/detach";

pub(crate) const SESSION_REVOKED_METHOD: &str = "_cc.leafai/session/revoked";

pub(crate) const SESSION_ATTACH_CAPABILITY: &str = "cc.leafai/sessionAttachment";

pub(crate) const SESSION_ENQUEUE_METHOD: &str = "_cc.leafai/session/enqueue";

pub(crate) const SESSION_PROMOTE_METHOD: &str = "_cc.leafai/session/promote";

pub(crate) const SESSION_DEQUEUE_METHOD: &str = "_cc.leafai/session/dequeue";

const SESSION_QUEUE_PROGRESS: &str = "_cc.leafai/session/queueProgress";

pub(crate) const SESSION_QUEUE_CAPABILITY: &str = "cc.leafai/sessionQueue";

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

        let owners = session_manager.clone();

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
            connections: ConnectionRegistry::with_policy(OwnerPolicy {
                sessions: owners,
                config: Arc::clone(&config),
            }),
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
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(crate) use tests::state_with_session;
#[cfg(test)]
pub(crate) mod tests_support;
