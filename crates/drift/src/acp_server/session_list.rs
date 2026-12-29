//! Listing, closing and deleting sessions.

use super::*;

impl AcpServer {
    /// Handles session close request — persists final state and removes from memory.
    pub(super) async fn handle_close_session(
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
        Self::end_session(&state, &session_id, "close").await;
        let _ = responder.respond(CloseSessionResponse::new());
    }

    /// Ends a session with the client that launched it, whoever else is watching.
    pub(super) async fn end_launched_session(state: &ServerState, session_id: &DriftSessionId) {
        // A delegation belongs to its parent session.
        if state.session_manager.delegation_session_ids().await.contains(session_id) {
            return;
        }
        // Someone else is closing it already. Whoever opens it now waits until this is over.
        let Ok(_freeze) = state.connections.prompts.freeze(&session_id.0) else { return };
        if let Some(token) = state.cancellations.lock().await.get(&session_id.0) {
            token.cancel();
        }
        let lifecycle_lock = state.session_manager.turn_guard(session_id).await;
        let _lifecycle_guard = lifecycle_lock.lock().await;
        Self::stop_session_work(state, session_id, Ending::All).await;
        // A launcher that opened it just before the freeze goes on with it.
        if !state.connections.has_launcher(&session_id.0) {
            Self::end_session(state, session_id, "close").await;
        }
    }

    /// Stops the background tasks, wake-ups and delegations of a session, and those of its
    /// delegations.
    pub(super) async fn stop_session_work(
        state: &ServerState,
        session_id: &DriftSessionId,
        ending: Ending,
    ) {
        let manager = &state.session_manager;
        let mut sessions = vec![(session_id.clone(), ending)];
        while let Some((id, ending)) = sessions.pop() {
            for delegation in manager.list_delegations(&id).await {
                if ending.covers(delegation.started_at) {
                    // One that has finished has nothing to stop.
                    let _ = manager.cancel_delegation(&id, &delegation.id).await;
                    sessions.push((delegation.sub_session_id, Ending::All));
                }
            }
            for task in manager.list_background_tasks(&id).await {
                if ending.covers(task.started_at) {
                    let _ = manager.cancel_background_task(&id, &task.id).await;
                }
            }
        }
    }

    /// Takes a session, whose turn guard the caller holds, out of memory with all it was running.
    async fn end_session(state: &ServerState, session_id: &DriftSessionId, reason: &str) {
        state.connections.prompts.clear(&session_id.0);
        run_session_end_hook(&state.hooks, session_id, reason).await;
        // Background commands and scripts belong to the session: with it gone there is nobody to
        // report to, and a command left running would go on unseen.
        state.session_manager.cancel_all_background_tasks(session_id).await;
        if let Err(e) = state.session_manager.close_session(session_id).await {
            tracing::warn!("Failed to close session {}: {}", session_id.0, e);
        }
        state.permissions.remove(&session_id.0).await;
        state.connections.remove_session(&session_id.0).await;
        state.connections.approvals().forget(&session_id.0);
        state.provider_overrides.lock().await.remove(&session_id.0);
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
    pub(super) async fn handle_list_sessions(
        state: ServerState,
        req: ListSessionsRequest,
        responder: agent_client_protocol::Responder<ListSessionsResponse>,
        epoch: ConnectionEpoch,
    ) {
        let process_cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        // `session/new` records the resolved folder, so a client that names it through a symlink
        // must find it too. Older sessions have the path as it was given.
        let resolved_filter = match &req.cwd {
            Some(cwd) => tokio::fs::canonicalize(cwd).await.ok(),
            None => None,
        };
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
                let owner = entry.metadata.owner.as_deref();
                if !state.connections.permits_listed(&entry.metadata.id, owner, &epoch) {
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
                    && Some(&session_cwd) != resolved_filter.as_ref()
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
    pub(super) fn historical_delegations(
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
    pub(super) async fn handle_delete_session(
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
}
