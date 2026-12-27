//! The permission mode and the config options of a session.

use super::*;

impl AcpServer {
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

    /// Handles session/set_mode — updates drift's actual permission-mode
    /// enforcement for this session (via a `PermissionRuntime` override, see
    /// [`crate::acp_permission::PermissionRuntime::set_mode_override`]), not
    /// just a persisted label. `mode_id` must be one of the five ids
    /// [`crate::config::PermissionMode::wire_id`] produces
    /// (`enforce`/`ask`/`bypass`/`plan`/`auto_approve`) -- an unknown id is
    /// rejected with a JSON-RPC error rather than silently accepted as an
    /// inert string, since a client that got `Ok` back for a typo'd id
    /// would reasonably believe the mode actually changed.
    pub(super) async fn handle_set_session_mode(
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
    pub(super) async fn handle_set_config_option(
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
}
