//! Creating, loading, resuming and attaching sessions.

use super::*;

/// Emits a `session_info_update` session update reporting a new title for
/// `session_id`, in response to the `session_info_update` tool. No-op when no
/// notification sink is wired (e.g. a workflow step with no live ACP
/// connection) -- the persisted metadata write in the caller still applies
/// either way, so the title is not lost, just not announced live.
pub(super) fn send_session_info_update(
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

impl AcpServer {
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

    /// Sends the advertised slash-command list to the client for `session_id`.
    /// Best-effort: a send failure is logged, never fatal.
    pub(super) fn advertise_commands(connection: &ConnectionTo<Client>, session_id: SessionId) {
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
    pub(super) fn resolve_new_session_cwd(requested: &std::path::Path) -> std::path::PathBuf {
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
    pub(super) async fn handle_new_session(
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
        if let Some(owner) = epoch.owner() {
            state.session_manager.set_session_owner(&session.id, owner).await;
        }
        state.connections.insert(session.id.0.clone(), epoch.clone(), connection.clone()).await;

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

        Self::take_attach_meta(&state, &session.id, req.meta.as_ref(), &epoch).await;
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
    pub(super) async fn ensure_session(state: &ServerState, raw_id: &str) {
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
    pub(super) async fn handle_load_session(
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

        state.connections.prompts.thawed(&raw_id).await;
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

        let id = DriftSessionId(raw_id.clone());
        Self::take_attach_meta(&state, &id, req.meta.as_ref(), &epoch).await;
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

    /// Takes what `drift acp --attach` puts in a request for a session: whether the session ends
    /// with the connection, and the variables of `--attach-env`. To be called when nothing more
    /// is to be done to the session, which ends here if the connection has gone meanwhile.
    pub(super) async fn take_attach_meta(
        state: &ServerState,
        id: &DriftSessionId,
        meta: Option<&serde_json::Map<String, serde_json::Value>>,
        epoch: &ConnectionEpoch,
    ) {
        let ends = meta.and_then(|m| m.get(crate::acp_attach::END_META_KEY))
            == Some(&serde_json::Value::Bool(true));
        // The variables themselves were taken out of the request as it arrived.
        let env = meta
            .and_then(|m| m.get(crate::acp_attach::ENV_META_KEY))
            .and_then(serde_json::Value::as_str)
            .and_then(|number| epoch.held_env(number));
        if !ends && env.is_none() {
            return;
        }
        let give = || {
            if let Some(env) = env {
                state.session_manager.set_session_env(id, epoch.id(), env);
            }
        };
        if let Registered::Gone { open_elsewhere: false } =
            state.connections.register(&id.0, epoch, ends, give).await
            && ends
        {
            Self::end_launched_session(state, id).await;
        }
    }

    /// Returns whether a session with `raw_id` can be loaded: it is already in
    /// memory, or it could be restored from disk. Restoring brings it into
    /// memory as a side effect, but an unknown ID is never created here — that
    /// is what distinguishes `session/load` from the create-if-absent paths.
    pub(super) async fn session_loadable(state: &ServerState, raw_id: &str) -> bool {
        state.session_manager.ensure_loaded(&DriftSessionId(raw_id.to_string())).await
    }

    /// Handles session resume request — restores a session so execution can continue.
    ///
    /// Like `handle_load_session`, deliberately never calls
    /// `SessionManager::set_session_cwd` even though `ResumeSessionRequest`
    /// carries its own `cwd` field -- see that handler's doc comment for
    /// why a session's working directory is fixed at `session/new` and
    /// must never be changed on a later resume.
    pub(super) async fn handle_resume_session(
        state: ServerState,
        req: ResumeSessionRequest,
        responder: agent_client_protocol::Responder<ResumeSessionResponse>,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
    ) {
        let raw_id: String = req.session_id.0.to_string();
        info!("Resuming session: {}", raw_id);
        state.connections.prompts.thawed(&raw_id).await;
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
        let id = DriftSessionId(raw_id.clone());
        Self::take_attach_meta(&state, &id, req.meta.as_ref(), &epoch).await;
        let mode_state = Self::build_session_mode_state(&state, &raw_id).await;
        let meta = Self::build_session_metadata_meta(&state, &raw_id).await;
        let _ = responder
            .respond(ResumeSessionResponse::new().modes(Some(mode_state)).meta(Some(meta)));
        Self::advertise_commands(&connection, req.session_id.clone());
    }

    /// The attachment extension is deliberately not a load/resume alias.
    pub(super) async fn handle_session_attachment(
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

    pub(super) async fn session_attachment(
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
}
