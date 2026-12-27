//! A small ready-made [`ServerState`] with a scripted provider, for tests of
//! things built on top of the server (see `agent_link`).

use super::*;

pub(crate) fn state() -> ServerState {
    let provider: Arc<Mutex<dyn TextGenerator>> =
        Arc::new(Mutex::new(drift_provider::MockProvider::new(vec![
            drift_provider::GenerateResponse {
                provider_replay: None,
                text: "ok".to_string(),
                tool_calls: vec![],
                tool_results: vec![],
                is_finished: true,
                truncated: false,
                reasoning_content: None,
                usage: None,
                model_used: None,
            },
        ])));
    let session_manager = SessionManager::new();
    ServerState {
        provider_config: None,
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
        max_generations_per_turn: None,
        default_tool_timeout: Duration::from_secs(30),
        client_capabilities: Arc::new(tokio::sync::RwLock::new(None)),
        client_ext_tools: Arc::new(tokio::sync::RwLock::new(Vec::new())),
        active_wakeups: Default::default(),
        resolved_path: None,
        provider_overrides: Default::default(),
        config: Arc::new(crate::config::DriftConfig::default()),
    }
}
