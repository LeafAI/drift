//! The tools offered to the model, those of the client included.

use super::*;

/// One client-side tool selected for the model's tool list by
/// [`AcpServer::plan_client_tools`]: the model-facing name/description/schema
/// plus the ACP wire method the invoker sends when the model calls it.
pub(super) struct PlannedClientTool {
    pub(super) tool_name: String,
    pub(super) description: String,
    pub(super) schema: schemars::Schema,
    pub(super) wire_method: String,
}

impl AcpServer {
    /// Resolves a registry-miss tool name to the client-side wire method it
    /// invokes, or `None` when the name isn't a client tool. Canonical
    /// catalog names map to their spec methods; `_`-prefixed names are
    /// extension methods invoked verbatim (ACP's extension namespace, which
    /// no built-in or MCP tool name uses).
    pub(super) fn client_tool_wire_method(name: &str) -> Option<String> {
        if let Some(tool) = drift_tools::canonical_client_tool(name) {
            return Some(tool.wire_method.to_string());
        }
        if name.starts_with('_') {
            return Some(name.to_string());
        }
        None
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
    pub(super) fn plan_client_tools(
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
    pub(super) async fn client_tool_invoker(
        state: &ServerState,
        session_id: &str,
    ) -> Option<Arc<dyn drift_tools::ClientToolInvoker>> {
        let connection = state.connections.pick_one(session_id).await?;
        Some(Arc::new(crate::client_tool_invoker::AcpClientToolInvoker::new(
            session_id.to_string(),
            connection,
        )))
    }

    /// The `delegate` tool's description, with the providers that the config gives a purpose.
    pub(super) fn delegate_description(config: &crate::config::DriftConfig) -> String {
        let mut text = drift_tools::delegate_tool_description().to_string();
        let providers = config.providers_with_a_use();
        if !providers.is_empty() {
            text.push_str(" Give `provider` when a task is what one of these is for:");
            for (name, model, purpose) in providers {
                text.push_str(&format!("\n- {name} ({model}): {purpose}"));
            }
        }
        text
    }

    pub(super) async fn build_llm_tool_list(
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
                Self::delegate_description(&state.config),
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
                drift_tools::TASK_STOP_TOOL_NAME,
                drift_tools::task_stop_tool_description(),
                drift_tools::task_stop_tool_schema(),
            ),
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
}
