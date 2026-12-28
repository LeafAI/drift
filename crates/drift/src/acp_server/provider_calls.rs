//! Calling the model, and reporting usage and rate limits.

use super::*;

/// Format a token count as a compact human-readable string.
///
/// Below 1,000 the raw number is returned; 1,000+ is scaled to `K` and
/// 1,000,000+ to `M`, each with one decimal place (trailing `.0` trimmed).
/// e.g. `512` → `"512"`, `1_200` → `"1.2K"`, `128_000` → `"128K"`,
/// `1_500_000` → `"1.5M"`.
pub(crate) fn format_token_count(n: u64) -> String {
    fn scale(n: u64, unit: u64, suffix: &str) -> String {
        let whole = n / unit;
        let tenths = (n % unit) * 10 / unit;
        if tenths == 0 { format!("{whole}{suffix}") } else { format!("{whole}.{tenths}{suffix}") }
    }
    if n >= 1_000_000 {
        scale(n, 1_000_000, "M")
    } else if n >= 1_000 {
        scale(n, 1_000, "K")
    } else {
        n.to_string()
    }
}

impl AcpServer {
    /// Builds and sends a per-turn `SessionUpdate::UsageUpdate` notification.
    ///
    /// Reads the post-accumulation session totals and emits a `UsageUpdate`
    /// with a `_meta` breakdown (turn-level and session-level counters).
    /// Best-effort: any channel error is silently discarded.
    pub(super) async fn send_usage_update(
        state: &ServerState,
        session_id: &DriftSessionId,
        usage: &drift_provider::TokenUsage,
        model_used: Option<&str>,
        sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) {
        let sink = match sink {
            Some(s) => s,
            None => return,
        };

        let totals = match state.session_manager.session_brief(session_id).await {
            Ok(s) => s.token_usage,
            Err(_) => return,
        };

        let mut meta = serde_json::Map::new();
        meta.insert("input".into(), usage.input_tokens.into());
        meta.insert("output".into(), usage.output_tokens.into());
        meta.insert("cacheRead".into(), usage.cache_read_tokens.into());
        meta.insert("cacheNew".into(), usage.cache_creation_tokens.into());
        meta.insert("turnTotal".into(), usage.total().into());
        meta.insert("sessionCacheHitTokens".into(), totals.cache_hit_tokens.into());
        meta.insert("sessionTotalTokens".into(), totals.total_tokens.into());

        // Human-readable (M/K) variants for clients that surface `_meta`.
        // `usedHuman` mirrors the numeric `used` field on the notification
        // itself (context_total(): input + cache_read + cache_creation +
        // output — how much of the context window this turn occupies), not
        // `total()` (the billable/cost total, which excludes fresh input).
        // The two must agree since both describe the "used" side of the
        // used/size context-budget pair shown to the client.
        meta.insert("usedHuman".into(), format_token_count(usage.context_total()).into());
        meta.insert("sizeHuman".into(), format_token_count(state.context_window).into());
        meta.insert("inputHuman".into(), format_token_count(usage.input_tokens).into());
        meta.insert("outputHuman".into(), format_token_count(usage.output_tokens).into());
        meta.insert("turnTotalHuman".into(), format_token_count(usage.total()).into());
        if let Some(m) = model_used {
            meta.insert("model".into(), m.into());
        }
        meta.insert(
            "sessionTotalTokensHuman".into(),
            format_token_count(totals.total_tokens).into(),
        );

        let update = SessionUpdate::UsageUpdate(
            UsageUpdate::new(usage.context_total(), state.context_window).meta(meta),
        );
        let notification = SessionNotification::new(SessionId::new(session_id.0.clone()), update);
        let _ = sink.send(notification);
    }

    /// Wraps [`Self::call_provider`] with per-session I/O logging: records the
    /// request before the call, each streaming chunk as it arrives, and the
    /// response (or error) after, each to the session's `io.jsonl`. Logging
    /// failures are warnings, never fatal.
    pub(super) async fn call_provider_logged(
        state: &ServerState,
        session_id: &DriftSessionId,
        messages: aisdk::core::messages::Messages,
        tool_list: aisdk::core::tools::ToolList,
        stream_sink: &Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
    ) -> drift_provider::DriftProviderResult<drift_provider::GenerateResponse> {
        let rendered: Vec<serde_json::Value> = messages
            .iter()
            .map(|m| {
                serde_json::to_value(StoredMessage::from(m)).unwrap_or(serde_json::Value::Null)
            })
            .collect();
        if let Err(e) = state.session_manager.record_io_request(session_id, rendered).await {
            tracing::warn!("Failed to record io request for session {}: {}", session_id.0, e);
        }

        // When streaming, interpose a forwarding task that logs every chunk to
        // `io.jsonl` so dropped/missing deltas can be identified by comparing
        // the stream-chunk records with the final assembled result.
        let (interposer, interposer_handle) = match stream_sink {
            Some(original_sink) => {
                let (interposer_tx, mut interposer_rx) =
                    tokio::sync::mpsc::unbounded_channel::<drift_provider::StreamDelta>();
                let mgr = state.session_manager.clone();
                let sid = session_id.clone();
                let forward_to = original_sink.clone();
                let handle = crate::log_writer::spawn(async move {
                    let mut seq: u64 = 0;
                    while let Some(delta) = interposer_rx.recv().await {
                        seq += 1;
                        if matches!(delta, drift_provider::StreamDelta::Activity) {
                            if forward_to.send(delta).is_err() {
                                break;
                            }
                            continue;
                        }
                        let (delta_type, content) = match &delta {
                            drift_provider::StreamDelta::Activity => continue,
                            drift_provider::StreamDelta::Text(t) => ("text_delta", t.clone()),
                            drift_provider::StreamDelta::Reasoning(r) => {
                                ("reasoning_delta", r.clone())
                            }
                        };
                        if let Err(e) =
                            mgr.record_io_stream_chunk(&sid, seq, delta_type, &content).await
                        {
                            tracing::warn!(
                                "Failed to record stream chunk for session {}: {}",
                                sid.0,
                                e
                            );
                        }
                        // Forward the delta to the original sink — a failure
                        // here means the client disconnected; we stop logging.
                        if forward_to.send(delta).is_err() {
                            break;
                        }
                    }
                });
                (Some(interposer_tx), Some(handle))
            }
            None => (None, None),
        };

        let diagnostic = crate::usage_diagnostics::GenerationDiagnostic::start(&session_id.0);
        let result = tracing::Instrument::instrument(
            Self::call_provider(state, session_id, messages, tool_list, &interposer),
            diagnostic.span(),
        )
        .await;
        diagnostic.finish(&result);

        // Drop the interposer sender so the forwarding task drains and exits.
        drop(interposer);
        if let Some(handle) = interposer_handle {
            let _ = handle.await;
        }

        // Log the final assembled result so stream chunks can be compared
        // against it to detect dropped deltas.
        if let Ok(resp) = &result {
            let event = ProviderIoEvent::StreamFinal {
                timestamp: chrono::Utc::now().to_rfc3339(),
                text: resp.text.clone(),
                reasoning_content: resp.reasoning_content.clone(),
            };
            if let Err(e) = state.session_manager.record_io_event(session_id, event).await {
                tracing::warn!("Failed to record stream final for session {}: {}", session_id.0, e);
            }
        }

        let event = match &result {
            Ok(resp) => ProviderIoEvent::Response {
                timestamp: chrono::Utc::now().to_rfc3339(),
                response: serde_json::to_value(resp).unwrap_or(serde_json::Value::Null),
            },
            Err(e) => ProviderIoEvent::Error {
                timestamp: chrono::Utc::now().to_rfc3339(),
                message: e.to_string(),
            },
        };
        if let Err(e) = state.session_manager.record_io_event(session_id, event).await {
            tracing::warn!("Failed to record io response for session {}: {}", session_id.0, e);
        }

        result
    }

    /// Issues a single provider call (streaming or not) over `messages`,
    /// resolved to `session_id`'s [`Self::effective_provider`] -- its own
    /// `_cc.leafai/provider/set` override if one is installed, else the server's
    /// startup default.
    pub(super) async fn call_provider(
        state: &ServerState,
        session_id: &DriftSessionId,
        messages: aisdk::core::messages::Messages,
        tool_list: aisdk::core::tools::ToolList,
        stream_sink: &Option<tokio::sync::mpsc::UnboundedSender<drift_provider::StreamDelta>>,
    ) -> drift_provider::DriftProviderResult<drift_provider::GenerateResponse> {
        let provider = Self::effective_provider(state, session_id).await;
        let mut provider = drift_provider::acquire_generator(&provider).await;
        // Synced here, on the generator this call is about to use, rather
        // than via a separate standalone `provider.lock().await` earlier in
        // the turn (the previous behavior of `ensure_system_message` and the
        // session-creation paths): that earlier acquisition contended for
        // the *same* mutex an already-running turn held for its entire LLM
        // HTTP round-trip, which made every subsequent `session/prompt` --
        // including slash commands, e.g. `/delegate`, which never reach
        // this function at all -- visibly stall until the in-flight
        // generation completed.
        //
        // `acquire_generator` is what lets *different sessions* generate at
        // the same time: a provider that can be snapshotted (every real
        // one) hands this call a private copy and releases the shared
        // mutex at once, instead of keeping it locked for the whole
        // round-trip. Never `lock().await` the provider around a
        // generation: that puts every other session's turn in line behind
        // this one.
        //
        // No `set_tool_documentation` here: the tool list already carries
        // every tool's description and JSON schema, and the Markdown
        // rendering `generate_tool_documentation` produces is the same
        // information again (~20 KB per request on the Anthropic path).
        // `docs/anthropic.md` records that the OAuth gate never depended
        // on body size, so nothing needs the duplicate.
        let effort = state
            .session_manager
            .session_config_option(session_id, Self::THINKING_CONFIG_ID)
            .await
            .filter(|value| value != "default" && Self::THINKING_LEVELS.contains(&value.as_str()));
        drift_provider::with_reasoning_effort(effort, async {
            match stream_sink {
                Some(sink) => {
                    provider
                        .generate_text_with_tools_streaming(messages, Some(tool_list), sink.clone())
                        .await
                }
                None => provider.generate_text_with_tools(messages, Some(tool_list)).await,
            }
        })
        .await
    }

    /// Emits a client-visible `AgentThoughtChunk` notice that compaction ran.
    /// Best-effort: a closed channel is ignored.
    /// Emits the always-on HTTP 429 notice: which model was rate limited and
    /// the raw provider error. Sent whether or not a `{429}` nudge is
    /// configured; callers without a sink still get the tracing warning.
    pub(super) async fn emit_rate_limit_notice(
        session_id: &DriftSessionId,
        model: &str,
        err: &AcpServerError,
        sink: &Option<tokio::sync::mpsc::UnboundedSender<SessionNotification>>,
    ) {
        let sink = match sink {
            Some(s) => s,
            None => return,
        };
        let update = SessionUpdate::AgentThoughtChunk(ContentChunk::new(
            create_text_content_block(format!("[rate limited: HTTP 429 from {model}: {err}]")),
        ));
        let notification = SessionNotification::new(SessionId::new(session_id.0.clone()), update);
        let _ = sink.send(notification);
    }
}
