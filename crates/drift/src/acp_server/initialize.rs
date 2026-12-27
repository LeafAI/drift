//! Answering `initialize` and `authenticate`.

use super::*;

impl AcpServer {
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
    pub(super) fn client_ext_tools_meta_source(
        req: &InitializeRequest,
    ) -> Option<&serde_json::Map<String, serde_json::Value>> {
        req.client_capabilities.meta.as_ref().or(req.meta.as_ref())
    }

    /// Handles initialize request.
    pub(super) async fn handle_initialize(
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
    pub(super) fn advertised_config_options_meta() -> serde_json::Value {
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

    /// Sorted tool names for the initialize `_meta.tools` list: the tools a model is offered.
    ///
    /// Built by the same code that builds each request's tool list ([`Self::build_llm_tool_list`]),
    /// so the two cannot drift apart: registry tools, connected MCP servers' `server__tool` names,
    /// and the tools the turn loop intercepts (`plan`, `ask_user`, `delegate`, `code_exec` when
    /// `code_mode` is on, ...), minus whatever the worker policy forbids. Client-side tools are not
    /// included: they depend on the connected client's capabilities, which `initialize` is still
    /// negotiating. MCP listing failures are logged and skipped.
    pub(super) async fn initialize_meta_tool_names(state: &ServerState) -> Vec<String> {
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

    /// Handles authenticate request — accepts any method (Drift runs locally, no auth needed).
    pub(super) async fn handle_authenticate(
        _state: ServerState,
        _req: AuthenticateRequest,
        responder: agent_client_protocol::Responder<AuthenticateResponse>,
    ) {
        let _ = responder.respond(AuthenticateResponse::new());
    }
}
