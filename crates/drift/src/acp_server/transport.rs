//! Serving ACP over stdio and WebSocket, and routing requests to their handlers.

use super::*;

impl AcpServer {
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
        epoch.mark_local();

        // Use tokio's blocking stdout/stdin rather than ACP's Stdio (which
        // wraps stdout in `blocking::Unblock` → O_NONBLOCK). When the pipe
        // buffer fills because the peer isn't reading fast enough, a
        // non-blocking write fails with EAGAIN (os error 35), which
        // propagates through the transport task and kills the JSON-RPC
        // server.  tokio's stdout handles backpressure by blocking in
        // `spawn_blocking` instead — the process stays alive and recovers
        // once the peer catches up.
        let (stdin, stdout) = (tokio::io::stdin(), tokio::io::stdout());
        let session = state.preload_session_id.clone();
        let agent = Self::agent_component(state, epoch);
        if session.is_none() {
            agent
                .connect_to(ByteStreams::new(stdout.compat_write(), stdin.compat()))
                .await
                .map_err(AcpServerError::ProtocolError)?;
        } else {
            // `--session`: the client's first `session/new` resumes it (see `acp_resume`).
            let (to_agent, agent_in) = tokio::io::duplex(64 * 1024);
            let (agent_out, from_agent) = tokio::io::duplex(64 * 1024);
            let resume = crate::acp_resume::Resume::new(session);
            let served =
                agent.connect_to(ByteStreams::new(agent_out.compat_write(), agent_in.compat()));
            let relayed = resume.relay(
                tokio::io::BufReader::new(stdin),
                stdout,
                to_agent,
                tokio::io::BufReader::new(from_agent),
            );
            let (served, relayed) = tokio::join!(served, relayed);
            served.map_err(AcpServerError::ProtocolError)?;
            relayed.map_err(|e| AcpServerError::Internal(format!("stdio: {e}")))?;
        }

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
        let epoch_init = epoch.clone();
        let epoch_close = epoch.clone();
        let epoch_delete = epoch.clone();
        let epoch_mode = epoch.clone();
        let epoch_config = epoch.clone();
        let epoch_cancel = epoch.clone();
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
        let epoch_dispatch = epoch.clone();
        let epoch_list = epoch.clone();
        // One per connection. The handlers below run in the dispatch loop, which reads the
        // next frame only when they return: anything that may wait goes in a lane.
        let lanes = SessionLanes::new(epoch.revoked.clone());
        let lanes_new = lanes.clone();
        let lanes_load = lanes.clone();
        let lanes_resume = lanes.clone();
        let lanes_close = lanes.clone();
        let lanes_list = lanes.clone();
        let lanes_delete = lanes.clone();
        let lanes_mode = lanes.clone();
        let lanes_config = lanes.clone();
        let lanes_prompt = lanes.clone();
        let lanes_dispatch = lanes.clone();

        Agent
            .builder()
            .name("drift-agent")
            .on_receive_request(
                move |initialize: InitializeRequest, responder, _connection| {
                    let state = state_init.clone();
                    let epoch = epoch_init.clone();
                    async move {
                        if initialize
                            .meta
                            .as_ref()
                            .and_then(|m| m.get("cc.leafai/peerClient"))
                            .and_then(serde_json::Value::as_bool)
                            == Some(true)
                        {
                            state.connections.enter_peer_mode(&epoch).await;
                        }
                        let checkpoints = initialize
                            .meta
                            .as_ref()
                            .and_then(|m| {
                                m.get(crate::session_history::HISTORY_CHECKPOINTS_META_KEY)
                            })
                            .and_then(serde_json::Value::as_bool)
                            == Some(true);
                        epoch.checkpoints.store(checkpoints, Ordering::SeqCst);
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
                    lanes_new.run(
                        NEW_SESSION_LANE,
                        Self::handle_new_session(state, new_session, responder, connection, epoch),
                    );
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |load_session: LoadSessionRequest,
                      responder,
                      connection: ConnectionTo<Client>| {
                    let state = state_load.clone();
                    let epoch = epoch_load.clone();
                    // Restoring and replaying a long session takes long enough that, done
                    // here, it held up every other request on the connection: a client
                    // opening several sessions got them strictly one after another. The
                    // place in line is taken here, in arrival order; the work runs beside
                    // the dispatch loop.
                    let mut turn = lanes_load.enter(load_session.session_id.0.as_ref());
                    async move {
                        let spawn_conn = connection.clone();
                        let task = async move {
                            turn.reached().await;
                            Self::handle_load_session(
                                state,
                                load_session,
                                responder,
                                spawn_conn,
                                epoch,
                            )
                            .await;
                            drop(turn);
                            Ok::<(), AcpError>(())
                        };
                        if let Err(e) = connection.spawn(task) {
                            error!("Failed to spawn session/load handler: {e}");
                        }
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
                    let session = resume_session.session_id.0.to_string();
                    lanes_resume.run(
                        &session,
                        Self::handle_resume_session(
                            state,
                            resume_session,
                            responder,
                            connection,
                            epoch,
                        ),
                    );
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |close_session: CloseSessionRequest,
                      responder: agent_client_protocol::Responder<CloseSessionResponse>,
                      _connection| {
                    let state = state_close.clone();
                    let epoch = epoch_close.clone();
                    let session = close_session.session_id.0.to_string();
                    lanes_close.run(&session.clone(), async move {
                        if !state.connections.permits(&session, &epoch) {
                            let _ = responder.respond_with_error(AcpError::new(
                                -32602,
                                "session not found or not accessible",
                            ));
                            return;
                        }
                        Self::handle_close_session(state, close_session, responder, epoch).await;
                    });
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |list_sessions: ListSessionsRequest, responder, _connection| {
                    let state = state_list.clone();
                    let epoch = epoch_list.clone();
                    lanes_list.run(
                        LIST_LANE,
                        Self::handle_list_sessions(state, list_sessions, responder, epoch),
                    );
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |delete_session: DeleteSessionRequest,
                      responder: agent_client_protocol::Responder<DeleteSessionResponse>,
                      _connection| {
                    let state = state_delete.clone();
                    let epoch = epoch_delete.clone();
                    let session = delete_session.session_id.0.to_string();
                    lanes_delete.run(&session.clone(), async move {
                        if !state.connections.permits(&session, &epoch) {
                            let _ = responder.respond_with_error(AcpError::new(
                                -32602,
                                "session not found or not accessible",
                            ));
                            return;
                        }
                        Self::handle_delete_session(state, delete_session, responder).await;
                    });
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |set_mode: SetSessionModeRequest,
                      responder: agent_client_protocol::Responder<SetSessionModeResponse>,
                      _connection| {
                    let state = state_mode.clone();
                    let epoch = epoch_mode.clone();
                    let session = set_mode.session_id.0.to_string();
                    lanes_mode.run(&session.clone(), async move {
                        if !state.connections.permits(&session, &epoch) {
                            let _ = responder.respond_with_error(AcpError::new(
                                -32602,
                                "session not found or not accessible",
                            ));
                            return;
                        }
                        Self::handle_set_session_mode(state, set_mode, responder).await;
                    });
                    async { Ok(()) }
                },
                on_receive_request!(),
            )
            .on_receive_request(
                move |set_config: SetSessionConfigOptionRequest,
                      responder: agent_client_protocol::Responder<
                    SetSessionConfigOptionResponse,
                >,
                      _connection| {
                    let state = state_config.clone();
                    let epoch = epoch_config.clone();
                    let session = set_config.session_id.0.to_string();
                    lanes_config.run(&session.clone(), async move {
                        if !state.connections.permits(&session, &epoch) {
                            let _ = responder.respond_with_error(AcpError::new(
                                -32602,
                                "session not found or not accessible",
                            ));
                            return;
                        }
                        Self::handle_set_config_option(state, set_config, responder).await;
                    });
                    async { Ok(()) }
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
                move |prompt: PromptRequest,
                      responder: agent_client_protocol::Responder<PromptResponse>,
                      connection: ConnectionTo<Client>| {
                    let state = state_prompt.clone();
                    let epoch = epoch_prompt.clone();
                    let lanes = lanes_prompt.clone();
                    async move {
                        // Before any later frame is looked at: it narrows what they may do.
                        if crate::agent_conn::depth_from_meta(prompt.meta.as_ref()) > 0 {
                            state.connections.enter_peer_mode(&epoch).await;
                        }
                        // The lane holds the prompt behind earlier requests for its session (its
                        // output must not land in the middle of a `session/load`'s replay) and
                        // admits successive prompts in arrival order. It is left as soon as the
                        // prompt is queued: later requests do not wait for the turn.
                        let session = prompt.session_id.0.to_string();
                        lanes.run(&session, async move {
                            let ticket = match Self::admit_prompt(&state, &prompt, &epoch).await {
                                Ok(ticket) => ticket,
                                Err(error) => {
                                    let _ = responder.respond_with_error(error);
                                    return;
                                }
                            };
                            if let Some(ticket) = ticket.as_ref() {
                                let id = Some(ticket.id());
                                Self::queue_progress(&connection, &prompt, "queued", id);
                            }
                            Self::spawn_prompt(state, prompt, responder, connection, epoch, ticket);
                        });
                        Ok(())
                    }
                },
                on_receive_request!(),
            )
            .on_receive_notification(
                move |cancel: CancelNotification, _connection| {
                    let state = state_cancel.clone();
                    let epoch = epoch_cancel.clone();
                    async move {
                        if !state.connections.permits(cancel.session_id.0.as_ref(), &epoch) {
                            return Ok(());
                        }
                        Self::handle_cancel(state, cancel).await;
                        Ok(())
                    }
                },
                on_receive_notification!(),
            )
            .on_receive_dispatch(
                move |message: Dispatch, cx: ConnectionTo<Client>| {
                    let state = state_dispatch.clone();
                    let epoch = epoch_dispatch.clone();
                    let lanes = lanes_dispatch.clone();
                    async move {
                        let (method, session) = match &message {
                            // Responses to requests *we* initiated (e.g.
                            // `session/request_permission`) must be forwarded to
                            // the awaiting task; dropping the router cancels its
                            // oneshot and the request fails with "never received".
                            Dispatch::Response(..) => {
                                let Dispatch::Response(result, router) = message else {
                                    return Ok(());
                                };
                                return router.route_with_result(result);
                            }
                            // Fire-and-forget: erroring on unhandled notifications breaks
                            // session resume where clients may replay cached dispatches
                            // the server no longer cares about.
                            Dispatch::Notification(_) => return Ok(()),
                            Dispatch::Request(request, _) => (
                                request.method().to_string(),
                                request
                                    .params()
                                    .get("sessionId")
                                    .and_then(|v| v.as_str())
                                    .map(str::to_string),
                            ),
                        };
                        // Immediate, and about a prompt that is already queued: neither waits
                        // for anything, so neither has to wait its turn.
                        if method == SESSION_PROMOTE_METHOD {
                            Self::handle_promote(&state, message, &epoch);
                            return Ok(());
                        }
                        if method == SESSION_DEQUEUE_METHOD {
                            Self::handle_dequeue(&state, message, &epoch);
                            return Ok(());
                        }
                        // Before any later frame is looked at: it narrows what they may do.
                        if method == SESSION_ENQUEUE_METHOD {
                            state.connections.enter_peer_mode(&epoch).await;
                        }
                        lanes.run(session.as_deref().unwrap_or(OTHER_LANE), async move {
                            Self::handle_extension(state, message, cx, epoch).await;
                        });
                        Ok(())
                    }
                },
                agent_client_protocol::on_receive_dispatch!(),
            )
            // The peer has stopped sending: answer what it had sent before the connection ends
            // (over stdio the process ends with it).
            .on_close(move |_connection| async move {
                lanes.idle().await;
                Ok(())
            })
    }

    /// Runs an admitted prompt's turn beside everything else on the connection.
    pub(super) fn spawn_prompt(
        state: ServerState,
        prompt: PromptRequest,
        responder: agent_client_protocol::Responder<PromptResponse>,
        connection: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
        ticket: Option<crate::prompt_queue::Ticket>,
    ) {
        // Web clients opt in per prompt. Peers, management commands and
        // ordinary ACP clients retain connection-scoped cancellation.
        let keep_running = ticket.is_some()
            && !epoch.is_peer()
            && epoch.revoked.is_some()
            && prompt
                .meta
                .as_ref()
                .and_then(|m| m.get("cc.leafai/keepRunning"))
                .and_then(serde_json::Value::as_bool)
                == Some(true);
        let expiry = epoch.revoked.clone().filter(|_| keep_running && epoch.owner().is_some());
        let turn_conn = connection.clone();
        let task = async move {
            use futures::FutureExt;
            let session = prompt.session_id.0.to_string();
            crate::log_writer::scope(&session, async move {
                let handled = std::panic::AssertUnwindSafe(Self::handle_prompt_request(
                    state, prompt, responder, turn_conn, epoch, ticket, expiry,
                ))
                .catch_unwind()
                .await;
                if let Err(payload) = handled {
                    error!("prompt handler panicked: {}", panic_message(payload.as_ref()));
                }
            })
            .await;
            Ok::<(), AcpError>(())
        };
        if keep_running {
            tokio::spawn(task);
        } else if let Err(e) = connection.spawn(task) {
            error!("Failed to spawn prompt handler: {e}");
        }
    }

    /// Handles an extension request (`_cc.leafai/...`): each group of methods
    /// has a module, and `provider_set` answers what the others do not claim, if only to say
    /// that there is no such method.
    pub(super) async fn handle_extension(
        state: ServerState,
        other: Dispatch,
        cx: ConnectionTo<Client>,
        epoch: ConnectionEpoch,
    ) {
        if let Dispatch::Request(ref req, _) = other {
            let m = req.method();
            if m == SESSION_ATTACH_METHOD || m == SESSION_DETACH_METHOD {
                Self::handle_session_attachment(&state, other, cx, epoch).await;
                return;
            }
            if m == SESSION_ENQUEUE_METHOD {
                Self::handle_enqueue(&state, other, cx, epoch).await;
                return;
            }
            if epoch.is_peer() {
                if let Dispatch::Request(_, responder) = other {
                    let _ = responder.respond_with_result(Err(AcpError::new(
                        -32601,
                        "extension not available to peer clients",
                    )));
                }
                return;
            }
            if m == crate::session_history::SESSION_HISTORY_METHOD {
                Self::handle_session_history(&state, other, &epoch).await;
                return;
            }
            if crate::projects::is_project_method(m) {
                crate::projects::handle_dispatch(&state, other, &epoch).await;
                return;
            }
            #[cfg(feature = "web")]
            if crate::web_workspace::is_workspace_store_method(m) {
                crate::web_workspace::handle_dispatch(&state, other, &epoch).await;
                return;
            }
            if crate::workspace_files::is_workspace_method(m) {
                crate::workspace_files::handle_dispatch(&state, other, epoch.owner()).await;
                return;
            }
        }
        crate::provider_set::handle_dispatch(&state, other).await;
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
}
