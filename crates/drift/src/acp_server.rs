//! ACP Server - Agent Client Protocol Server Implementation
//!
//! Implements the ACP server wiring layer for the Drift AI agent framework,
//! handling stdio transport, prompt requests, and MCP tool registration.

use agent_client_protocol::schema::{
    AgentCapabilities, ContentBlock, ContentChunk, InitializeRequest, InitializeResponse,
    NewSessionRequest, NewSessionResponse, PromptRequest, PromptResponse, SessionId,
    SessionNotification, SessionUpdate, StopReason, TextContent,
};
use agent_client_protocol::{
    Agent, Client, ConnectionTo, Dispatch, Error as AcpError, Stdio, on_receive_request,
};
use aisdk::core::messages::Message;
use aisdk::core::tools::ToolResultInfo as AisdkToolResultInfo;
use drift_core::{
    LoopDefinition, LoopEngine, SessionId as DriftSessionId, SessionManager, TrajectoryEvent,
};
use drift_provider::{
    create_filtered_tool_list_from_registry, create_tool_list_from_registry, DriftProvider,
    DriftProviderConfig, TextGenerator, ToolCall, ToolResult,
};
use drift_tools::ToolRegistry;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Mutex;
use tracing::{debug, error, info};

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
}

/// Result type for ACP server operations.
pub type AcpServerResult<T> = Result<T, AcpServerError>;

/// Shared state for the ACP server.
#[derive(Clone)]
pub struct ServerState {
    /// Loop engine for managing agent loops.
    pub loop_engine: Arc<Mutex<LoopEngine>>,
    /// AI provider for text generation.
    pub provider: Arc<Mutex<dyn TextGenerator>>,
    /// Registry of available tools.
    pub tool_registry: Arc<ToolRegistry>,
    /// Session manager with optional persistence.
    pub session_manager: SessionManager,
}

/// Extracts text content from a list of ContentBlocks.
fn extract_text_from_prompt(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text_content) => Some(text_content.text.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Creates a Text ContentBlock from a string.
fn create_text_content_block(text: String) -> ContentBlock {
    ContentBlock::Text(TextContent::new(text))
}

/// ACP Server for the Drift AI agent framework.
pub struct AcpServer {
    /// Shared server state.
    state: ServerState,
}

impl AcpServer {
    /// Creates a new AcpServer with the given configuration.
    pub fn new(
        provider_config: DriftProviderConfig,
        tool_registry: ToolRegistry,
        session_manager: SessionManager,
    ) -> AcpServerResult<Self> {
        let provider = DriftProvider::new(provider_config)?;
        let loop_engine = LoopEngine::new();

        let state = ServerState {
            loop_engine: Arc::new(Mutex::new(loop_engine)),
            provider: Arc::new(Mutex::new(provider)) as Arc<Mutex<dyn TextGenerator>>,
            tool_registry: Arc::new(tool_registry),
            session_manager,
        };

        Ok(Self { state })
    }

    /// Runs the ACP server with stdio transport.
    pub async fn run(self) -> AcpServerResult<()> {
        info!("Starting Drift ACP server...");

        let state = self.state.clone();
        let state_init = state.clone();
        let state_session = state.clone();
        let state_prompt = state.clone();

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
                move |new_session: NewSessionRequest, responder, _connection| {
                    let state = state_session.clone();
                    async move {
                        Self::handle_new_session(state, new_session, responder).await;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |prompt: PromptRequest, responder, connection| {
                    let state = state_prompt.clone();
                    async move {
                        Self::handle_prompt_request(state, prompt, responder, connection).await;
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_dispatch(
                move |message: Dispatch, cx: ConnectionTo<Client>| {
                    async move {
                        message.respond_with_error(
                            agent_client_protocol::util::internal_error("unhandled message"),
                            cx,
                        )
                    }
                },
                agent_client_protocol::on_receive_dispatch!(),
            )
            .connect_to(Stdio::new())
            .await
            .map_err(AcpServerError::ProtocolError)?;

        info!("Drift ACP server shutdown complete.");
        Ok(())
    }

    /// Handles initialize request.
    async fn handle_initialize(
        _state: ServerState,
        req: InitializeRequest,
        responder: agent_client_protocol::Responder<InitializeResponse>,
    ) {
        info!("Received initialize request");
        let _ = responder.respond(
            InitializeResponse::new(req.protocol_version)
                .agent_capabilities(AgentCapabilities::new()),
        );
    }

    /// Handles new session request.
    async fn handle_new_session(
        state: ServerState,
        _req: NewSessionRequest,
        responder: agent_client_protocol::Responder<NewSessionResponse>,
    ) {
        let session = state
            .session_manager
            .create_session("ACP Session".to_string())
            .await;
        info!("Creating new session: {}", session.id.0);

        let acp_session_id: SessionId = session.id.0.clone().into();
        let _ = responder.respond(NewSessionResponse::new(acp_session_id));
    }

    /// Handles a prompt request with tool calling support.
    async fn handle_prompt_request(
        state: ServerState,
        req: PromptRequest,
        responder: agent_client_protocol::Responder<PromptResponse>,
        connection: ConnectionTo<Client>,
    ) {
        let raw_id: String = req.session_id.0.to_string();
        debug!("Received prompt request for session: {}", raw_id);

        let session_id = DriftSessionId(raw_id.clone());

        // Create session if it doesn't exist (or reuse existing)
        if !state.session_manager.session_exists(&session_id).await {
            state
                .session_manager
                .create_session_with_id(&raw_id, "ACP Session".to_string())
                .await;
        }

        let user_text = extract_text_from_prompt(&req.prompt);
        state
            .session_manager
            .add_message(&session_id, Message::User(user_text.clone().into()))
            .await
            .ok();

        // Record user trajectory event
        let _ = state
            .session_manager
            .record_event(
                &session_id,
                TrajectoryEvent::User {
                    timestamp: chrono::Utc::now().to_rfc3339(),
                    content: user_text,
                },
            )
            .await;

        match Self::run_tool_calling_loop(state.clone(), &session_id).await {
            Ok(final_response) => {
                let chunk = ContentChunk::new(create_text_content_block(final_response));
                let notification = SessionNotification::new(
                    req.session_id.clone(),
                    SessionUpdate::AgentMessageChunk(chunk),
                );

                if let Err(e) = connection.send_notification(notification) {
                    error!("Failed to send notification: {}", e);
                }

                let _ = responder.respond(PromptResponse::new(StopReason::EndTurn));
            }
            Err(e) => {
                error!("Tool calling loop error: {}", e);
                let _ = responder.respond_with_error(AcpError::new(
                    -32603,
                    format!("Failed to generate response: {}", e),
                ));
            }
        }
    }

    /// Runs the tool calling loop until completion.
    async fn run_tool_calling_loop(
        state: ServerState,
        session_id: &DriftSessionId,
    ) -> AcpServerResult<String> {
        const MAX_TOOL_ITERATIONS: u32 = 10;
        let mut iteration = 0;

        while iteration < MAX_TOOL_ITERATIONS {
            iteration += 1;

            let messages = state
                .session_manager
                .get_messages(session_id)
                .await?;

            let tool_list = create_tool_list_from_registry(&state.tool_registry);

            let response = {
                let mut provider = state.provider.lock().await;
                provider
                    .generate_text_with_tools(messages, Some(tool_list))
                    .await?
            };

            if response.is_finished || response.tool_calls.is_empty() {
                state
                    .session_manager
                    .add_message(session_id, Message::Assistant(response.text.clone().into()))
                    .await?;

                let _ = state
                    .session_manager
                    .record_event(
                        session_id,
                        TrajectoryEvent::Assistant {
                            timestamp: chrono::Utc::now().to_rfc3339(),
                            content: response.text.clone(),
                        },
                    )
                    .await;

                return Ok(response.text);
            }

            // Record tool use events before execution
            for tc in &response.tool_calls {
                let _ = state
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
                    .await;
            }

            let tool_results =
                Self::execute_tool_calls(&state.tool_registry, &response.tool_calls).await;

            // Record tool result events
            for result in &tool_results {
                let _ = state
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
                    .await;
            }

            state
                .session_manager
                .add_message(session_id, Message::Assistant(response.text.clone().into()))
                .await?;

            for result in &tool_results {
                state
                    .session_manager
                    .add_message(session_id, Self::create_tool_message(result))
                    .await?;
            }
        }

        Err(AcpServerError::InvalidRequest(format!(
            "Maximum tool iterations ({}) exceeded",
            MAX_TOOL_ITERATIONS
        )))
    }

    /// Executes tool calls with timeout protection and returns results.
    /// Tool calls are executed in parallel while maintaining result order.
    async fn execute_tool_calls(
        registry: &Arc<ToolRegistry>,
        tool_calls: &[ToolCall],
    ) -> Vec<ToolResult> {
        const DEFAULT_TOOL_TIMEOUT_SECS: u64 = 30;

        let mut handles = Vec::with_capacity(tool_calls.len());

        for tool_call in tool_calls {
            let registry_arc = Arc::clone(registry);
            let tool_name = tool_call.name.clone();
            let tool_args = tool_call.arguments.clone();
            let tool_id = tool_call.id.clone();

            let handle = tokio::spawn(async move {
                let tool_name_inner = tool_name.clone();
                let tool_id_inner = tool_id.clone();

                let result = tokio::time::timeout(
                    tokio::time::Duration::from_secs(DEFAULT_TOOL_TIMEOUT_SECS),
                    tokio::task::spawn_blocking(move || {
                        match registry_arc.get(&tool_name_inner) {
                            Some(tool) => match tool.execute(&tool_args) {
                                Ok(content) => ToolResult {
                                    name: tool_name_inner.clone(),
                                    content,
                                    is_error: false,
                                    id: tool_id_inner.clone(),
                                },
                                Err(e) => ToolResult {
                                    name: tool_name_inner.clone(),
                                    content: serde_json::json!({ "error": e.to_string() }),
                                    is_error: true,
                                    id: tool_id_inner.clone(),
                                },
                            },
                            None => ToolResult {
                                name: tool_name_inner.clone(),
                                content: serde_json::json!({ "error": format!("Tool not found: {}", tool_name_inner) }),
                                is_error: true,
                                id: tool_id_inner.clone(),
                            },
                        }
                    }),
                )
                .await;

                match result {
                    Ok(Ok(tool_result)) => tool_result,
                    Ok(Err(join_error)) => ToolResult {
                        name: tool_name.clone(),
                        content: serde_json::json!({ "error": format!("Tool execution panicked: {}", join_error) }),
                        is_error: true,
                        id: tool_id,
                    },
                    Err(_timeout) => ToolResult {
                        name: tool_name.clone(),
                        content: serde_json::json!({ "error": format!("Tool execution timed out after {} seconds", DEFAULT_TOOL_TIMEOUT_SECS) }),
                        is_error: true,
                        id: tool_id,
                    },
                }
            });

            handles.push(handle);
        }

        let results = futures::future::join_all(handles).await;

        results
            .into_iter()
            .map(|result| match result {
                Ok(tool_result) => tool_result,
                Err(join_error) => ToolResult {
                    name: "unknown".to_string(),
                    content: serde_json::json!({ "error": format!("Tool task failed: {}", join_error) }),
                    is_error: true,
                    id: None,
                },
            })
            .collect()
    }

    /// Creates an aisdk Tool message from our ToolResult.
    fn create_tool_message(result: &ToolResult) -> Message {
        let mut tool_info = AisdkToolResultInfo::new(&result.name);
        if let Some(id) = &result.id {
            tool_info.id(id.clone());
        }
        if result.is_error {
            tool_info.output(serde_json::json!({ "error": result.content }));
        } else {
            tool_info.output(result.content.clone());
        }
        Message::Tool(tool_info)
    }

    /// Runs an agent loop with the given goal.
    pub async fn run_agent_loop(
        state: ServerState,
        session_id: &str,
        goal: &str,
        max_iterations: u32,
    ) -> AcpServerResult<String> {
        info!(
            "Starting agent loop for session {} with goal: {}",
            session_id, goal
        );

        if max_iterations == 0 {
            return Err(AcpServerError::InvalidRequest(
                "max_iterations must be greater than 0".to_string(),
            ));
        }

        let loop_def = LoopDefinition {
            name: format!("loop-{}", session_id),
            description: format!("Agent loop for goal: {}", goal),
            goal: goal.to_string(),
            tools: Vec::new(),
            mcp_tools: Vec::new(),
            progress_prompts: Vec::new(),
            termination: vec![drift_core::TerminationConfig::MaxIterations {
                max: max_iterations,
            }],
        };

        Self::run_agent_loop_with_definition(state, session_id, loop_def).await
    }

    /// Runs an agent loop using a pre-defined LoopDefinition with tool calling support.
    pub async fn run_agent_loop_with_definition(
        state: ServerState,
        session_id: &str,
        loop_def: LoopDefinition,
    ) -> AcpServerResult<String> {
        info!(
            "Starting agent loop '{}' for session {} with goal: {}",
            loop_def.name, session_id, loop_def.goal
        );

        let session_id_struct = DriftSessionId(session_id.to_string());
        {
            let mut loop_engine = state.loop_engine.lock().await;
            loop_engine.start_loop(session_id_struct.clone(), loop_def.clone())?;
        }

        let system_prompt = format!(
            "You are an AI assistant working to accomplish the following goal: {}\n\n\
             Provide your best response to help achieve this goal. Use tools when helpful.",
            loop_def.goal
        );

        if !state
            .session_manager
            .session_exists(&session_id_struct)
            .await
        {
            state
                .session_manager
                .create_session_with_id(session_id, "Agent Loop".to_string())
                .await;
        }

        for msg in Message::builder()
            .system(&system_prompt)
            .user(&loop_def.goal)
            .build()
        {
            state
                .session_manager
                .add_message(&session_id_struct, msg)
                .await
                .ok();
        }

        let max_iterations = loop_def
            .termination
            .iter()
            .find_map(|t| match t {
                drift_core::TerminationConfig::MaxIterations { max } => Some(*max),
                _ => None,
            })
            .unwrap_or(10);

        const MAX_TOOL_ITERATIONS: u32 = 10;
        let mut iteration = 0;
        let mut final_response = String::new();

        while iteration < max_iterations {
            let mut tool_iteration = 0;
            let mut current_response_text = String::new();

            while tool_iteration < MAX_TOOL_ITERATIONS {
                let messages = state
                    .session_manager
                    .get_messages(&session_id_struct)
                    .await?;

                let tool_filter = if loop_def.tools.is_empty() {
                    None
                } else {
                    Some(loop_def.tools.as_slice())
                };
                let tool_list = create_filtered_tool_list_from_registry(
                    &state.tool_registry,
                    tool_filter,
                );
                let tools_option = if tool_list.tools.lock().unwrap().is_empty() {
                    None
                } else {
                    Some(tool_list)
                };

                let response = {
                    let mut provider = state.provider.lock().await;
                    provider
                        .generate_text_with_tools(messages, tools_option)
                        .await?
                };

                current_response_text = response.text.clone();

                if response.is_finished || response.tool_calls.is_empty() {
                    state
                        .session_manager
                        .add_message(
                            &session_id_struct,
                            Message::Assistant(response.text.clone().into()),
                        )
                        .await?;

                    let _ = state
                        .session_manager
                        .record_event(
                            &session_id_struct,
                            TrajectoryEvent::Assistant {
                                timestamp: chrono::Utc::now().to_rfc3339(),
                                content: response.text.clone(),
                            },
                        )
                        .await;

                    break;
                }

                for tc in &response.tool_calls {
                    let _ = state
                        .session_manager
                        .record_event(
                            &session_id_struct,
                            TrajectoryEvent::ToolUse {
                                timestamp: chrono::Utc::now().to_rfc3339(),
                                tool_name: tc.name.clone(),
                                arguments: tc.arguments.clone(),
                                tool_call_id: tc.id.clone(),
                            },
                        )
                        .await;

                    let mut loop_engine = state.loop_engine.lock().await;
                    let _ = loop_engine.record_tool_call(&session_id_struct);
                }

                let tool_results =
                    Self::execute_tool_calls(&state.tool_registry, &response.tool_calls).await;

                for result in &tool_results {
                    let _ = state
                        .session_manager
                        .record_event(
                            &session_id_struct,
                            TrajectoryEvent::ToolResult {
                                timestamp: chrono::Utc::now().to_rfc3339(),
                                tool_name: result.name.clone(),
                                content: result.content.clone(),
                                is_error: result.is_error,
                                tool_call_id: result.id.clone(),
                            },
                        )
                        .await;
                }

                state
                    .session_manager
                    .add_message(
                        &session_id_struct,
                        Message::Assistant(response.text.clone().into()),
                    )
                    .await?;

                for result in &tool_results {
                    state
                        .session_manager
                        .add_message(&session_id_struct, Self::create_tool_message(result))
                        .await?;
                }

                tool_iteration += 1;
            }

            if tool_iteration >= MAX_TOOL_ITERATIONS {
                return Err(AcpServerError::InvalidRequest(format!(
                    "Maximum tool iterations ({}) exceeded",
                    MAX_TOOL_ITERATIONS
                )));
            }

            let state_loop = {
                let mut loop_engine = state.loop_engine.lock().await;
                loop_engine.run_iteration(&session_id_struct, Some(&current_response_text))?
            };

            if state_loop == drift_core::LoopState::Terminated {
                final_response = current_response_text;
                break;
            }

            final_response = current_response_text;
            iteration += 1;
        }

        let outcome = {
            let mut loop_engine = state.loop_engine.lock().await;
            loop_engine.terminate_loop(&session_id_struct)?
        };
        info!("Agent loop completed: {}", outcome.summary);

        Ok(final_response)
    }

    /// Gets a reference to the server state.
    pub fn state(&self) -> &ServerState {
        &self.state
    }

    /// Gets the list of registered tool names.
    pub fn list_tools(&self) -> Vec<String> {
        self.state.tool_registry.list()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drift_provider::{GenerateResponse, MockProvider};
    use drift_tools::Tool as DriftTool;
    use serde_json::Value;
    use std::error::Error;

    struct MockTool;

    impl DriftTool for MockTool {
        fn name(&self) -> &str {
            "mock_tool"
        }

        fn description(&self) -> &str {
            "A mock tool for testing"
        }

        fn execute(&self, input: &Value) -> Result<Value, Box<dyn Error + Send + Sync>> {
            Ok(serde_json::json!({
                "result": "success",
                "input": input
            }))
        }
    }

    fn make_session_manager() -> SessionManager {
        SessionManager::new()
    }

    #[tokio::test]
    async fn test_session_manager_add_and_get_messages() {
        let manager = make_session_manager();
        let session = manager
            .create_session_with_id("test-session", "Test".to_string())
            .await;

        manager
            .add_message(&session.id, Message::User("Hello".into()))
            .await
            .unwrap();

        let messages = manager.get_messages(&session.id).await.unwrap();
        assert_eq!(messages.len(), 1);
    }

    #[test]
    fn test_acp_server_list_tools_empty() {
        let config =
            DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let registry = ToolRegistry::new();
        let session_manager = make_session_manager();

        let server = AcpServer::new(config, registry, session_manager).unwrap();
        assert!(server.list_tools().is_empty());
    }

    #[test]
    fn test_acp_server_list_tools_with_tools() {
        let config =
            DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let mut registry = ToolRegistry::new();
        registry.register("mock_tool", MockTool);
        let session_manager = make_session_manager();

        let server = AcpServer::new(config, registry, session_manager).unwrap();
        let tools = server.list_tools();
        assert_eq!(tools.len(), 1);
        assert!(tools.contains(&"mock_tool".to_string()));
    }

    #[test]
    fn test_acp_server_state_access() {
        let config =
            DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let registry = ToolRegistry::new();
        let session_manager = make_session_manager();

        let server = AcpServer::new(config, registry, session_manager).unwrap();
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

    // ========================================================================
    // Tool Calling Tests
    // ========================================================================

    #[tokio::test]
    async fn test_execute_tool_calls_empty() {
        let registry = Arc::new(ToolRegistry::new());
        let tool_calls: Vec<drift_provider::ToolCall> = Vec::new();

        let results = AcpServer::execute_tool_calls(&registry, &tool_calls).await;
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

        let results = AcpServer::execute_tool_calls(&registry, &tool_calls).await;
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

        let results = AcpServer::execute_tool_calls(&registry, &tool_calls).await;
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

        let results = AcpServer::execute_tool_calls(&registry, &tool_calls).await;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].name, "mock_tool");
        assert_eq!(results[1].name, "echo_tool");
        assert!(!results[0].is_error);
        assert!(!results[1].is_error);
    }

    #[test]
    fn test_acp_server_error_max_iterations_display() {
        let error =
            AcpServerError::InvalidRequest("Maximum tool iterations (10) exceeded".to_string());
        assert!(error.to_string().contains("10"));
    }

    // ========================================================================
    // Tool Message Conversion Tests
    // ========================================================================

    #[test]
    fn test_create_tool_message_success() {
        let tool_result = ToolResult {
            name: "file/read".to_string(),
            content: serde_json::json!({ "content": "hello world" }),
            is_error: false,
            id: Some("call-123".to_string()),
        };

        let message = AcpServer::create_tool_message(&tool_result);

        match message {
            Message::Tool(info) => {
                assert_eq!(info.tool.name, "file/read");
                assert_eq!(info.tool.id, "call-123");
                assert!(info.output.is_ok());
            }
            _ => panic!("Expected Tool message"),
        }
    }

    #[test]
    fn test_create_tool_message_error() {
        let tool_result = ToolResult {
            name: "file/read".to_string(),
            content: serde_json::json!({ "error": "file not found" }),
            is_error: true,
            id: Some("call-456".to_string()),
        };

        let message = AcpServer::create_tool_message(&tool_result);

        match message {
            Message::Tool(info) => {
                assert_eq!(info.tool.name, "file/read");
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
            name: "shell/exec".to_string(),
            content: serde_json::json!({ "output": "test" }),
            is_error: false,
            id: None,
        };

        let message = AcpServer::create_tool_message(&tool_result);

        match message {
            Message::Tool(info) => {
                assert_eq!(info.tool.name, "shell/exec");
                assert!(info.tool.id.is_empty());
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
        registry.register("slow_tool", SlowTool {
            counter: counter.clone(),
            sleep_ms: 100,
        });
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
        let results = AcpServer::execute_tool_calls(&registry, &tool_calls).await;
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

        let results = AcpServer::execute_tool_calls(&registry, &tool_calls).await;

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

        let results = AcpServer::execute_tool_calls(&registry, &tool_calls).await;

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

        let results = AcpServer::execute_tool_calls(&registry, &tool_calls).await;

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

    // ========================================================================
    // Agent Loop with Tool Calling Tests
    // ========================================================================

    #[tokio::test]
    async fn test_agent_loop_with_tools_filtering() {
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
            ) -> Result<Value, Box<dyn Error + Send + Sync>> {
                Ok(serde_json::json!({ "tool": "excluded", "input": input }))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("filtered_tool1", FilteredTool1);
        registry.register("filtered_tool2", FilteredTool2);
        registry.register("excluded_tool", ExcludedTool);
        let registry = Arc::new(registry);

        let loop_def = LoopDefinition {
            name: "test-loop".to_string(),
            description: "Test loop".to_string(),
            goal: "Test goal".to_string(),
            tools: vec!["filtered_tool1".to_string(), "filtered_tool2".to_string()],
            mcp_tools: Vec::new(),
            progress_prompts: Vec::new(),
            termination: vec![drift_core::TerminationConfig::MaxIterations { max: 1 }],
        };

        let tool_filter = if loop_def.tools.is_empty() {
            None
        } else {
            Some(loop_def.tools.as_slice())
        };
        let tool_list = create_filtered_tool_list_from_registry(&registry, tool_filter);
        let tools = tool_list.tools.lock().unwrap();

        assert_eq!(tools.len(), 2);
        let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert!(tool_names.contains(&"filtered_tool1"));
        assert!(tool_names.contains(&"filtered_tool2"));
        assert!(!tool_names.contains(&"excluded_tool"));
    }

    #[tokio::test]
    async fn test_agent_loop_no_tools_fallback() {
        let registry = Arc::new(ToolRegistry::new());

        let _loop_def = LoopDefinition {
            name: "test-loop".to_string(),
            description: "Test loop".to_string(),
            goal: "Test goal".to_string(),
            tools: Vec::new(),
            mcp_tools: Vec::new(),
            progress_prompts: Vec::new(),
            termination: vec![drift_core::TerminationConfig::MaxIterations { max: 1 }],
        };

        let tool_list = create_filtered_tool_list_from_registry(&registry, None);
        let tools = tool_list.tools.lock().unwrap();

        assert!(tools.is_empty());
    }

    #[test]
    fn test_agent_loop_goal_check_termination() {
        let loop_def = LoopDefinition {
            name: "test-loop".to_string(),
            description: "Test loop".to_string(),
            goal: "write a Rust hello world program".to_string(),
            tools: Vec::new(),
            mcp_tools: Vec::new(),
            progress_prompts: Vec::new(),
            termination: vec![drift_core::TerminationConfig::GoalCheck {
                prompt: "task complete".to_string(),
            }],
        };

        let session_id = DriftSessionId("test-session".to_string());
        let mut active_loop = drift_core::ActiveLoop::new(loop_def, session_id);
        active_loop.increment_iteration();

        assert!(!active_loop.check_termination(Some("I'm still working on it")));

        assert!(active_loop
            .check_termination(Some("I have write a Rust hello world program as requested")));

        assert!(active_loop.check_termination(Some("task complete: Rust hello world")));
    }

    #[test]
    fn test_agent_loop_goal_check_prompt_matching() {
        let loop_def = LoopDefinition {
            name: "test-loop".to_string(),
            description: "Test loop".to_string(),
            goal: "analyze Q4 2024 sales data report".to_string(),
            tools: Vec::new(),
            mcp_tools: Vec::new(),
            progress_prompts: Vec::new(),
            termination: vec![drift_core::TerminationConfig::GoalCheck {
                prompt: "analysis done".to_string(),
            }],
        };

        let session_id = DriftSessionId("test-session".to_string());
        let mut active_loop = drift_core::ActiveLoop::new(loop_def, session_id);
        active_loop.increment_iteration();

        assert!(!active_loop.check_termination(Some("Fetching sales data")));

        assert!(active_loop.check_termination(Some("The analysis done for Q4 2024 sales data report")));

        assert!(active_loop.check_termination(Some(
            "I have completed the analysis done for the Q4 2024 sales data report"
        )));
    }

    #[test]
    fn test_agent_loop_goal_check_empty_goal() {
        let loop_def = LoopDefinition {
            name: "test-loop".to_string(),
            description: "Test loop".to_string(),
            goal: "".to_string(),
            tools: Vec::new(),
            mcp_tools: Vec::new(),
            progress_prompts: Vec::new(),
            termination: vec![drift_core::TerminationConfig::GoalCheck {
                prompt: "task complete".to_string(),
            }],
        };

        let session_id = DriftSessionId("test-session".to_string());
        let mut active_loop = drift_core::ActiveLoop::new(loop_def, session_id);
        active_loop.increment_iteration();

        assert!(!active_loop.check_termination(Some("task complete")));
    }

    #[test]
    fn test_agent_loop_goal_check_no_response() {
        let loop_def = LoopDefinition {
            name: "test-loop".to_string(),
            description: "Test loop".to_string(),
            goal: "test goal".to_string(),
            tools: Vec::new(),
            mcp_tools: Vec::new(),
            progress_prompts: Vec::new(),
            termination: vec![drift_core::TerminationConfig::GoalCheck {
                prompt: "done".to_string(),
            }],
        };

        let session_id = DriftSessionId("test-session".to_string());
        let mut active_loop = drift_core::ActiveLoop::new(loop_def, session_id);
        active_loop.increment_iteration();

        assert!(!active_loop.check_termination(None));
    }

    #[test]
    fn test_loop_definition_tools_field() {
        let yaml = r#"
name: test_loop
description: A test loop
goal: Complete the task
tools:
  - tool1
  - tool2
  - tool3
termination:
  - type: MaxIterations
    config:
      max: 10
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();

        assert_eq!(def.tools.len(), 3);
        assert_eq!(def.tools[0], "tool1");
        assert_eq!(def.tools[1], "tool2");
        assert_eq!(def.tools[2], "tool3");
    }

    #[test]
    fn test_loop_definition_tools_empty_by_default() {
        let yaml = r#"
name: test_loop
description: A test loop
goal: Complete the task
termination:
  - type: MaxIterations
    config:
      max: 10
"#;
        let def = LoopDefinition::from_yaml(yaml).unwrap();

        assert!(def.tools.is_empty());
    }

    // ========================================================================
    // E2E Agent Loop with MockProvider
    // ========================================================================

    #[tokio::test]
    async fn test_agent_loop_mock_e2e() {
        let responses = vec![
            GenerateResponse {
                text: "Let me check something.".to_string(),
                tool_calls: vec![ToolCall {
                    name: "mock_tool".to_string(),
                    arguments: serde_json::json!({"action": "check"}),
                    id: Some("call-1".to_string()),
                }],
                is_finished: false,
            },
            GenerateResponse {
                text: "Now let me write the result.".to_string(),
                tool_calls: vec![ToolCall {
                    name: "mock_tool".to_string(),
                    arguments: serde_json::json!({"action": "write"}),
                    id: Some("call-2".to_string()),
                }],
                is_finished: false,
            },
            GenerateResponse {
                text: "Task completed successfully. All operations passed.".to_string(),
                tool_calls: vec![],
                is_finished: true,
            },
        ];

        let mock = MockProvider::new(responses);
        let provider: Arc<tokio::sync::Mutex<dyn TextGenerator>> =
            Arc::new(tokio::sync::Mutex::new(mock));

        let mut tool_registry = ToolRegistry::new();
        tool_registry.register("mock_tool", MockTool);

        let state = ServerState {
            loop_engine: Arc::new(tokio::sync::Mutex::new(LoopEngine::new())),
            provider,
            tool_registry: Arc::new(tool_registry),
            session_manager: make_session_manager(),
        };

        let yaml = r#"
name: e2e_mock_test
description: E2E test with MockProvider
goal: Complete the task successfully
tools:
  - mock_tool
termination:
  - type: MaxIterations
    config:
      max: 1
"#;
        let loop_def = LoopDefinition::from_yaml(yaml).unwrap();

        let state_check = state.clone();
        let result = AcpServer::run_agent_loop_with_definition(
            state,
            "e2e-test-session",
            loop_def,
        )
        .await;

        assert!(
            result.is_ok(),
            "E2E agent loop should complete: {:?}",
            result.err()
        );
        let text = result.unwrap();
        assert!(
            text.contains("Task completed successfully"),
            "Final response should contain expected text, got: {}",
            text
        );

        let engine = state_check.loop_engine.lock().await;
        assert!(
            engine.get_loop(&DriftSessionId("e2e-test-session".to_string())).is_none(),
            "Loop should be removed after termination"
        );
    }
}
