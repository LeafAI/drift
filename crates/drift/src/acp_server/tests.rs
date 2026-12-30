//! Unit tests of the ACP server, one file per topic. What several of them use is here.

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
// ========================================================================
// Client-side tool tests (capability gating + routing)
// ========================================================================

use agent_client_protocol::schema::v1::FileSystemCapabilities;
// ========================================================================
// background_turn_prompters: who a wakeup / follow-up turn may ask
// ========================================================================

use crate::config::PermissionMode;

mod background;
mod basics;
mod client_tools;
mod compaction;
mod delegation;
mod followup;
mod generation;
mod hooks;
mod initialize;
mod mcp_config;
mod mcp_tools;
mod messages;
mod notifications;
mod nudges;
mod permissions;
mod plan;
mod provider_override;
mod rate_limit;
mod session_metadata;
mod sessions;
mod special_tools;
mod spill;
mod system_prompt;
mod tool_catalog;
mod tool_execution;
mod tool_timeouts;
mod turn;
mod wakeup_merging;
mod wakeup_requests;
mod wakeups;
mod web_crawl;
mod worker_policy;
mod workflow;
mod workflow_evaluate;
mod workflow_limits;
mod workflow_sessions;
mod workflow_steps;
mod workflow_tools;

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
    results: std::sync::Mutex<std::collections::VecDeque<DriftProviderResult<GenerateResponse>>>,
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

/// Helper: builds a `ServerState` around `provider` with the given
/// `compaction` policy and `context_window`, and a session pre-seeded
/// with `last_context_tokens` (simulating "as of the prior turn").
async fn state_with_context_usage(
    provider: impl TextGenerator + 'static,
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
        provider_config: None,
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
        max_generations_per_turn: None,
        default_tool_timeout: Duration::from_secs(30),
        client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
        client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
        active_wakeups: Default::default(),
        resolved_path: None,
        provider_overrides: Default::default(),
        config: std::sync::Arc::new(crate::config::DriftConfig::default()),
    };
    (state, sid)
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
        provider_config: None,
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
        max_generations_per_turn: None,
        default_tool_timeout: Duration::from_secs(30),
        client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
        client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
        active_wakeups: Default::default(),
        resolved_path: None,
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
    ) -> Pin<Box<dyn Future<Output = Result<(), drift_tools::McpError>> + Send + 'static>> {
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
    ) -> Pin<Box<dyn Future<Output = Result<Value, drift_tools::McpError>> + Send + 'a>> {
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
        provider_config: None,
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
        max_generations_per_turn: None,
        default_tool_timeout: Duration::from_secs(30),
        client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
        client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
        active_wakeups: Default::default(),
        resolved_path: None,
        provider_overrides: Default::default(),
        config: std::sync::Arc::new(crate::config::DriftConfig::default()),
    }
}

fn empty_mock_provider() -> Arc<Mutex<dyn TextGenerator>> {
    Arc::new(Mutex::new(MockProvider::new(vec![])))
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
    ) -> Pin<Box<dyn Future<Output = Result<Value, drift_tools::McpError>> + Send + 'a>> {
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

fn caps(read: bool, write: bool, terminal: bool) -> ClientCapabilities {
    ClientCapabilities::new()
        .fs(FileSystemCapabilities::new().read_text_file(read).write_text_file(write))
        .terminal(terminal)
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
    let session_manager =
        SessionManager::with_persistence(dir.to_path_buf(), "session-info-update-test".to_string());
    let session = session_manager.create_session("ACP Session".to_string()).await;
    let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
        Arc::new(tokio::sync::Mutex::new(MockProvider::new(vec![])));
    let state = ServerState {
        provider_config: None,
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
        max_generations_per_turn: None,
        default_tool_timeout: Duration::from_secs(30),
        client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
        client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
        active_wakeups: Default::default(),
        resolved_path: None,
        provider_overrides: Default::default(),
        config: std::sync::Arc::new(crate::config::DriftConfig::default()),
    };
    (state, session)
}

fn user_texts(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|m| match m {
            Message::User(u) => Some(u.content.clone()),
            _ => None,
        })
        .collect()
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

async fn start(
    state: &ServerState,
    session: &drift_core::Session,
    tc: &drift_provider::ToolCall,
) -> ToolResult {
    AcpServer::execute_special_tool(state, &session.id, &None, &None, None, None, tc).await
}

/// A server with one session, for tests elsewhere in the crate.
pub(crate) async fn state_with_session(dir: &std::path::Path) -> (ServerState, DriftSessionId) {
    let (state, session) = make_state_with_persisted_session(dir).await;
    (state, session.id)
}
