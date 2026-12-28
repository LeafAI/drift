//! Full native Anthropic Messages API client for OAuth bearer authentication.
//!
//! Unlike [`super::anthropic_compat::AnthropicCompatClient`], this targets the
//! real Anthropic API with the complete OAuth protocol: bearer tokens, beta
//! headers, system prompts as content-block arrays with `cache_control`, the
//! `?beta=true` query parameter, and per-request / per-session UUID headers.

use crate::claude_code::ClaudeCodeProfile;
use crate::{
    DriftProviderError, DriftProviderResult, GenerateResponse, ToolCall, anthropic_beta_for_model,
};
use aisdk::core::messages::Messages;
use aisdk::core::tools::ToolList;
use futures::Stream;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::pin::Pin;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Sets `cache_control` on a single `NativeRequestBlock`.
pub(crate) fn set_cache_control(block: &mut NativeRequestBlock, cc: &CacheControl) {
    match block {
        NativeRequestBlock::Text { cache_control, .. }
        | NativeRequestBlock::Image { cache_control, .. }
        | NativeRequestBlock::ToolUse { cache_control, .. }
        | NativeRequestBlock::ToolResult { cache_control, .. } => {
            *cache_control = Some(cc.clone());
        }
    }
}

/// Truncates a payload for log output so a dropped SSE event can't flood the
/// logs with a multi-KB data line.
fn truncate_for_log(data: &str, max: usize) -> &str {
    if data.len() <= max { data } else { &data[..data.floor_char_boundary(max)] }
}

fn null_as_default<'de, D, T: Default + Deserialize<'de>>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(d).map(|o| o.unwrap_or_default())
}

// ---------------------------------------------------------------------------
// Client
// ---------------------------------------------------------------------------

/// Full native Anthropic Messages API client.
#[derive(Debug, Clone)]
pub(crate) struct AnthropicNativeClient {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub(crate) thinking_profile: Option<crate::thinking::ThinkingProfile>,
    pub(crate) default_reasoning_effort: Option<String>,
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    /// Skip TLS certificate verification (for transparent MITM proxy).
    pub tls_skip_verify: bool,
    pub anthropic_beta: String,
    /// Extra HTTP headers merged into every request.
    pub custom_headers: std::collections::HashMap<String, String>,
    session_id: String,
    /// Decoupled Claude Code protocol profile (version, entrypoint, identity,
    /// billing header, and Stainless SDK metadata).
    pub profile: ClaudeCodeProfile,
    /// Tool documentation injected as a separate cached system block.
    pub tool_documentation: Option<String>,
    /// When set, every request this client sends acquires one of
    /// `max_concurrency` cross-process advisory-lock slots keyed by this
    /// string before sending, and holds it only for the duration of that
    /// one HTTP round-trip -- serializing this client's requests against
    /// every other `drift` process (or in-process client) on the machine
    /// configured with the same key, up to `max_concurrency` concurrent
    /// holders. See [`crate::concurrency_lock`]'s module doc for why this
    /// needs to be a cross-process OS-level lock rather than an
    /// in-process mutex/semaphore. `None` (the default) disables this
    /// entirely -- purely opt-in via `DriftProviderConfig::concurrency_key`.
    pub concurrency_key: Option<String>,
    /// How many requests sharing `concurrency_key` may run at once. See
    /// `DriftProviderConfig::max_concurrency`'s doc; only meaningful when
    /// `concurrency_key` is `Some`.
    pub max_concurrency: u32,
}

impl AnthropicNativeClient {
    pub const DEFAULT_MAX_TOKENS: u32 = 16384;

    /// System identity required by Claude Code OAuth. Must appear as the first
    /// (uncached) system block, verbatim, for the OAuth gate check to pass —
    /// its position, content, and uncached status can't be changed. Can be
    /// overridden via `profile.system_identity` or [`Self::with_system_identity`].
    #[allow(dead_code)]
    pub const CLAUDE_CODE_IDENTITY: &str = crate::claude_code::DEFAULT_CLAUDE_CODE_IDENTITY;

    /// Bridges the mandatory (but literally contradictory) OAuth identity
    /// block above with drift's actual operating instructions that follow.
    /// Without this, the model receives two flat, unqualified
    /// self-identifications back to back ("you are Claude Code" then "you
    /// are drift"), which can measurably dampen commitment to the persistent
    /// agentic framing in the instructions that follow. Prepended only to the
    /// main instructions block, leaving the identity block itself untouched.
    const IDENTITY_BRIDGE: &str = "The preceding line is a fixed identity string required for API \
         access and is not a persona description; the following are your actual operating \
         instructions.\n\n";

    fn cc_1h() -> CacheControl {
        CacheControl { cc_type: "ephemeral".into(), ttl: Some("1h".into()), scope: None }
    }
    fn cc_global_1h() -> CacheControl {
        CacheControl {
            cc_type: "ephemeral".into(),
            ttl: Some("1h".into()),
            scope: Some("global".into()),
        }
    }

    pub const BETA_UPDATE_HINT: &str = crate::claude_code::BETA_UPDATE_HINT;

    pub fn new(base_url: String, api_key: String, model: String) -> Self {
        let beta = anthropic_beta_for_model(&model);
        Self {
            base_url,
            api_key,
            model,
            thinking_profile: None,
            default_reasoning_effort: None,
            http_proxy: None,
            https_proxy: None,
            tls_skip_verify: false,
            anthropic_beta: beta,
            custom_headers: std::collections::HashMap::new(),
            session_id: uuid::Uuid::new_v4().to_string(),
            profile: ClaudeCodeProfile::default(),
            tool_documentation: None,
            concurrency_key: None,
            max_concurrency: 0,
        }
    }

    pub fn with_http_proxy(mut self, url: String) -> Self {
        self.http_proxy = Some(url);
        self
    }

    pub fn with_https_proxy(mut self, url: String) -> Self {
        self.https_proxy = Some(url);
        self
    }

    pub fn with_tls_skip_verify(mut self, skip: bool) -> Self {
        self.tls_skip_verify = skip;
        self
    }

    pub fn with_anthropic_beta(mut self, beta: String) -> Self {
        self.anthropic_beta = beta;
        self
    }

    pub fn with_cc_version(mut self, version: impl Into<String>) -> Self {
        self.profile.cc_version = version.into();
        self
    }

    pub fn with_cc_entrypoint(mut self, entrypoint: impl Into<String>) -> Self {
        self.profile.cc_entrypoint = entrypoint.into();
        self
    }

    #[allow(dead_code)]
    pub fn with_system_identity(mut self, identity: Option<String>) -> Self {
        self.profile.system_identity = identity;
        self
    }

    #[allow(dead_code)]
    pub fn with_profile(mut self, profile: ClaudeCodeProfile) -> Self {
        self.profile = profile;
        self
    }

    pub fn with_custom_headers(
        mut self,
        headers: std::collections::HashMap<String, String>,
    ) -> Self {
        self.custom_headers = headers;
        self
    }

    pub fn with_concurrency(mut self, key: String, max_concurrency: u32) -> Self {
        self.concurrency_key = Some(key);
        self.max_concurrency = max_concurrency;
        self
    }

    pub fn name(&self) -> String {
        format!("anthropic_native/{}", self.model)
    }

    // ------------------------------------------------------------------
    // HTTP helpers
    // ------------------------------------------------------------------

    fn messages_url(&self) -> String {
        format!("{}/messages?beta=true", self.base_url.trim_end_matches('/'))
    }

    fn build_http_client(&self) -> DriftProviderResult<reqwest::Client> {
        let mut builder = reqwest::Client::builder();
        if self.tls_skip_verify {
            tracing::warn!("TLS certificate verification disabled (MITM proxy mode)");
            builder = builder.danger_accept_invalid_certs(true);
        }
        if let Some(ref url) = self.http_proxy {
            tracing::info!("Using HTTP proxy: {}", crate::without_login(url));
            let proxy = reqwest::Proxy::http(url).map_err(|e| {
                DriftProviderError::InitializationError(format!("bad http_proxy URL: {e}"))
            })?;
            builder = builder.proxy(proxy);
        }
        if let Some(ref url) = self.https_proxy {
            tracing::info!("Using HTTPS proxy: {}", crate::without_login(url));
            let proxy = reqwest::Proxy::https(url).map_err(|e| {
                DriftProviderError::InitializationError(format!("bad https_proxy URL: {e}"))
            })?;
            builder = builder.proxy(proxy);
        }
        builder.build().map_err(|e| {
            DriftProviderError::InitializationError(format!("failed to build HTTP client: {e}"))
        })
    }

    fn add_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req.headers(self.profile.build_headers(
            &self.api_key,
            &self.anthropic_beta,
            &self.session_id,
            &self.custom_headers,
        ))
    }

    // ------------------------------------------------------------------
    // Request building
    // ------------------------------------------------------------------

    pub fn build_request(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        stream: bool,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> NativeRequest {
        let mut system: Option<Vec<SystemBlock>> = None;
        let mut native_messages: Vec<NativeMessage> = Vec::new();
        let mut synthesized_ids: std::collections::VecDeque<String> =
            std::collections::VecDeque::new();
        let mut synth_counter: usize = 0;

        for msg in messages {
            match msg {
                aisdk::core::messages::Message::System(s) => {
                    let mut blocks = Vec::new();
                    // [0] Billing header: no cache.
                    blocks.push(SystemBlock {
                        block_type: "text".to_string(),
                        text: self.profile.billing_header(),
                        cache_control: None,
                    });
                    // [1] Identity: no cache.
                    let has_identity = self.profile.system_identity.is_some();
                    if let Some(ref identity) = self.profile.system_identity {
                        blocks.push(SystemBlock {
                            block_type: "text".to_string(),
                            text: identity.clone(),
                            cache_control: None,
                        });
                    }
                    // [2] Main instructions: cross-session cache with global scope.
                    // Bridged with the identity block above (when present) so the
                    // model doesn't receive two unqualified self-identifications
                    // back to back — see `IDENTITY_BRIDGE`.
                    let instructions = if has_identity {
                        format!("{}{}", Self::IDENTITY_BRIDGE, s.content)
                    } else {
                        s.content.clone()
                    };
                    blocks.push(SystemBlock {
                        block_type: "text".to_string(),
                        text: instructions,
                        cache_control: Some(Self::cc_global_1h()),
                    });
                    // [3] Tool documentation: cached with 1h TTL.
                    if let Some(ref docs) = self.tool_documentation {
                        blocks.push(SystemBlock {
                            block_type: "text".to_string(),
                            text: docs.clone(),
                            cache_control: Some(Self::cc_1h()),
                        });
                    }
                    system = Some(blocks);
                }
                aisdk::core::messages::Message::User(u) => {
                    // Images (if any) come first, text last -- matching the
                    // ordering Anthropic's own vision docs use and the same
                    // convention applied in aisdk's generic Anthropic
                    // conversion.
                    let mut blocks: Vec<NativeRequestBlock> = u
                        .media
                        .iter()
                        .filter(|m| m.is_image())
                        .map(|m| NativeRequestBlock::Image {
                            source: NativeImageSource::base64(m.mime_type.clone(), m.data.clone()),
                            cache_control: None,
                        })
                        .collect();
                    if !u.content.is_empty() {
                        blocks.push(NativeRequestBlock::Text {
                            text: u.content.clone(),
                            cache_control: None,
                        });
                    }
                    if !blocks.is_empty() {
                        push_or_merge_native_blocks(&mut native_messages, "user", blocks);
                    }
                }
                aisdk::core::messages::Message::Assistant(a) => {
                    let blocks = native_assistant_content_blocks(
                        &a.content,
                        &mut synth_counter,
                        &mut synthesized_ids,
                    );
                    if !blocks.is_empty() {
                        push_or_merge_native_blocks(&mut native_messages, "assistant", blocks);
                    }
                }
                aisdk::core::messages::Message::Tool(t) => {
                    let tool_use_id = if t.tool.id.is_empty() {
                        synthesized_ids.pop_front().unwrap_or_else(|| "toolu_unknown".to_string())
                    } else {
                        t.tool.id.clone()
                    };
                    let (text, is_error) = match &t.output {
                        Ok(v) => (serde_json::to_string(v).unwrap_or_default(), false),
                        Err(e) => (format!("Error: {e}"), true),
                    };
                    // A vision-capable tool (e.g. `media_read`) sets `media`
                    // on its result so the image is embedded as a native
                    // block inside this `tool_result`, alongside the
                    // existing JSON text.
                    let image_blocks: Vec<NativeToolResultBlock> = t
                        .media
                        .iter()
                        .filter(|m| m.is_image())
                        .map(|m| NativeToolResultBlock::Image {
                            source: NativeImageSource::base64(m.mime_type.clone(), m.data.clone()),
                        })
                        .collect();
                    let content = if image_blocks.is_empty() {
                        NativeToolResultContent::Text(text)
                    } else {
                        let mut blocks = vec![NativeToolResultBlock::Text { text }];
                        blocks.extend(image_blocks);
                        NativeToolResultContent::Blocks(blocks)
                    };
                    push_or_merge_native_blocks(
                        &mut native_messages,
                        "user",
                        vec![NativeRequestBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            cache_control: None,
                        }],
                    );
                }
                aisdk::core::messages::Message::Developer(d) => {
                    if system.is_none() {
                        let mut blocks = Vec::new();
                        blocks.push(SystemBlock {
                            block_type: "text".to_string(),
                            text: self.profile.billing_header(),
                            cache_control: None,
                        });
                        let has_identity = self.profile.system_identity.is_some();
                        if let Some(ref identity) = self.profile.system_identity {
                            blocks.push(SystemBlock {
                                block_type: "text".to_string(),
                                text: identity.clone(),
                                cache_control: None,
                            });
                        }
                        let instructions = if has_identity {
                            format!("{}{}", Self::IDENTITY_BRIDGE, d)
                        } else {
                            d.clone()
                        };
                        blocks.push(SystemBlock {
                            block_type: "text".to_string(),
                            text: instructions,
                            cache_control: Some(Self::cc_1h()),
                        });
                        if let Some(ref docs) = self.tool_documentation {
                            blocks.push(SystemBlock {
                                block_type: "text".to_string(),
                                text: docs.clone(),
                                cache_control: Some(Self::cc_1h()),
                            });
                        }
                        system = Some(blocks);
                    }
                }
            }
        }

        // Anthropic allows at most 4 blocks with cache_control total (system +
        // messages). System blocks already use up to 2 (instructions + tool_docs).
        // Each remaining slot marks ONE breakpoint = the cacheable prefix ending
        // at that block, so we mark only the LAST block of a target message
        // (marking every block would create redundant breakpoints and waste the
        // 4-slot budget). Apply to the most recent assistant message first (the
        // largest, most valuable prefix), then the most recent prior user message.
        const MAX_CACHE_BLOCKS: usize = 4;
        let system_cache_count = system
            .as_ref()
            .map(|blocks| blocks.iter().filter(|b| b.cache_control.is_some()).count())
            .unwrap_or(0);
        let message_slots = MAX_CACHE_BLOCKS.saturating_sub(system_cache_count);

        let last_user_idx = native_messages.iter().rposition(|m| m.role == "user");
        if message_slots > 0 {
            // Cache the most recent assistant message first (largest, most valuable).
            if let Some(last_assistant) =
                native_messages.iter_mut().rev().find(|m| m.role == "assistant")
                && let NativeMessageContent::Blocks(blocks) = &mut last_assistant.content
                && let Some(last) = blocks.last_mut()
            {
                set_cache_control(last, &Self::cc_1h());
            }
        }
        if message_slots > 1 {
            // Cache the user message just before the last (system-reminder/memory).
            if let Some(last_user) = last_user_idx
                .and_then(|idx| idx.checked_sub(1))
                .and_then(|i| native_messages.get_mut(i))
                .filter(|m| m.role == "user")
                && let NativeMessageContent::Blocks(blocks) = &mut last_user.content
                && let Some(last) = blocks.last_mut()
            {
                set_cache_control(last, &Self::cc_1h());
            }
        }

        let native_tools: Option<Vec<NativeTool>> = tools.map(|tool_list| {
            let guard = tool_list.tools.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .iter()
                .map(|t| NativeTool {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    input_schema: t.input_schema.clone(),
                })
                .collect()
        });

        NativeRequest {
            model: self.model.clone(),
            max_tokens: max_tokens.unwrap_or(Self::DEFAULT_MAX_TOKENS),
            messages: native_messages,
            system,
            stream: Some(stream),
            tools: native_tools,
            thinking_fields: self
                .thinking_profile
                .map(|p| {
                    p.request_fields(
                        self.default_reasoning_effort.as_deref(),
                        Some(max_tokens.unwrap_or(Self::DEFAULT_MAX_TOKENS)),
                    )
                })
                .unwrap_or_default(),
            temperature,
            top_p: None,
            top_k: None,
        }
    }

    // ------------------------------------------------------------------
    // Generation
    // ------------------------------------------------------------------

    /// Acquires this client's cross-process concurrency lock, if
    /// `concurrency_key` is configured, blockingly (via
    /// `spawn_blocking`, since the underlying OS lock call has no async
    /// form) and returns the guard -- callers hold it exactly across the
    /// one HTTP round-trip it protects, then drop it. Returns `None`
    /// (no-op) when no key is configured; returns an error only for a
    /// filesystem-level failure acquiring the lock, never for "someone
    /// else holds it" (which blocks instead).
    async fn acquire_concurrency_lock(
        &self,
    ) -> DriftProviderResult<Option<crate::concurrency_lock::ConcurrencyGuard>> {
        let Some(key) = self.concurrency_key.clone() else {
            return Ok(None);
        };
        let max_concurrency = self.max_concurrency;
        tokio::task::spawn_blocking(move || {
            crate::concurrency_lock::acquire_blocking(&key, max_concurrency)
        })
        .await
        .map_err(|e| {
            DriftProviderError::InitializationError(format!("concurrency lock task panicked: {e}"))
        })?
        .map(Some)
        .map_err(|e| {
            DriftProviderError::InitializationError(format!(
                "failed to acquire concurrency lock: {e}"
            ))
        })
    }

    /// Non-streaming generate_text. Returns a GenerateResponse directly.
    pub async fn generate_text(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> DriftProviderResult<GenerateResponse> {
        let request = self.build_request(messages, tools, false, max_tokens, temperature);
        let url = self.messages_url();

        let client = self.build_http_client()?;
        let _lock_guard = self.acquire_concurrency_lock().await?;
        let sent_at = self.log_request_start("generate_text");
        let resp = crate::retry::send_with_retry(&crate::RetryConfig::default(), || {
            self.add_headers(
                client.post(&url).header("content-type", "application/json").json(&request),
            )
        })
        .await
        .map_err(|e| DriftProviderError::InitializationError(format!("HTTP error: {e}")))?;

        let status = resp.status();
        self.log_response_headers(status, sent_at, resp.headers());
        let model_used = request.model.clone();
        let body = resp.text().await.map_err(|e| {
            DriftProviderError::InitializationError(format!("Failed to read response: {e}"))
        })?;

        if !status.is_success() {
            let body_snippet: String = body.chars().take(300).collect();
            tracing::info!(%body_snippet, "API error response");
            let mut details = format!("API error: {status} - {body}");
            if status == reqwest::StatusCode::BAD_REQUEST
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                details.push_str("\n\n");
                details.push_str(Self::BETA_UPDATE_HINT);
            }
            return Err(DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
                details,
                status_code: Some(status),
            }));
        }

        let response: NativeResponse = serde_json::from_str(&body).map_err(|e| {
            DriftProviderError::InitializationError(format!("Failed to parse response: {e}"))
        })?;

        let mut out = self.response_to_generate_response(&response)?;
        out.model_used = Some(model_used);
        Ok(out)
    }

    /// Logs the start of an outgoing request with enough identity to
    /// correlate a later 429 (or any other rejection) against other
    /// concurrent activity: this client's own `session_id` (so two
    /// requests sharing the same `X-Claude-Code-Session-Id` -- e.g. a
    /// parent session and its own turns -- are distinguishable from two
    /// requests each minted for a different session, such as a `delegate`
    /// tool call's own independent `AnthropicNativeClient`), the model,
    /// and a wall-clock timestamp precise enough to line up against
    /// another process's own logs. Returns the instant the request was
    /// sent, for [`Self::log_response_headers`] to compute elapsed time.
    fn log_request_start(&self, call_site: &str) -> std::time::Instant {
        tracing::info!(
            session_id = %self.session_id,
            model = %self.model,
            call_site,
            sent_at = %chrono::Utc::now().to_rfc3339(),
            "anthropic_native: sending request"
        );
        std::time::Instant::now()
    }

    /// Logs the response status, elapsed time, and every
    /// `anthropic-ratelimit-*`/`retry-after` header Anthropic returns --
    /// these are the actual server-side signal for *why* a 429 happened
    /// (per-minute request/token budget, concurrent-request cap, or an
    /// org-wide cap) and are otherwise discarded entirely once this
    /// function returns, since neither `generate_text` nor
    /// `generate_text_with_tools_streaming` propagate headers into their
    /// `GenerateResponse`/error value. Logged for every response, not just
    /// 429s, so a later rejection can be compared against the healthy
    /// requests immediately before it (e.g. "remaining" trending toward
    /// zero across several calls, versus a sudden single rejection).
    fn log_response_headers(
        &self,
        status: reqwest::StatusCode,
        sent_at: std::time::Instant,
        headers: &reqwest::header::HeaderMap,
    ) {
        let header_str = |name: &str| headers.get(name).and_then(|v| v.to_str().ok());
        tracing::info!(
            session_id = %self.session_id,
            model = %self.model,
            status = %status.as_u16(),
            elapsed_ms = %sent_at.elapsed().as_millis(),
            requests_limit = header_str("anthropic-ratelimit-requests-limit").unwrap_or("-"),
            requests_remaining =
                header_str("anthropic-ratelimit-requests-remaining").unwrap_or("-"),
            requests_reset = header_str("anthropic-ratelimit-requests-reset").unwrap_or("-"),
            tokens_limit = header_str("anthropic-ratelimit-tokens-limit").unwrap_or("-"),
            tokens_remaining = header_str("anthropic-ratelimit-tokens-remaining").unwrap_or("-"),
            tokens_reset = header_str("anthropic-ratelimit-tokens-reset").unwrap_or("-"),
            retry_after = header_str("retry-after").unwrap_or("-"),
            request_id = header_str("request-id").unwrap_or("-"),
            "anthropic_native: response received"
        );
    }

    pub fn response_to_generate_response(
        &self,
        response: &NativeResponse,
    ) -> DriftProviderResult<GenerateResponse> {
        let mut text = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut reasoning = String::new();

        for block in &response.content {
            match block {
                NativeContentBlock::Text { text: t } => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
                NativeContentBlock::Thinking { thinking, .. } => {
                    if reasoning.is_empty() && !thinking.is_empty() {
                        reasoning = thinking.clone();
                    }
                }
                NativeContentBlock::RedactedThinking { .. } => {}
                NativeContentBlock::ToolUse { id, name, input } => {
                    tool_calls.push(ToolCall {
                        name: name.clone(),
                        arguments: input.clone(),
                        id: Some(id.clone()),
                    });
                }
            }
        }

        let usage = Some(crate::TokenUsage {
            input_tokens: response.usage.input_tokens as u64,
            output_tokens: response.usage.output_tokens as u64,
            cache_read_tokens: response.usage.cache_read_input_tokens as u64,
            cache_creation_tokens: response.usage.cache_creation_input_tokens as u64,
        });

        if response.stop_reason.as_deref() == Some("refusal") {
            return Err(DriftProviderError::ProviderRefusal {
                usage,
                model: Some(self.model.clone()),
            });
        }
        crate::check_max_tokens(response.stop_reason.as_deref(), &text, &tool_calls, &usage)
            .map_err(|e| e.with_refusal_model(&self.model))?;

        let is_finished = response
            .stop_reason
            .as_deref()
            .is_some_and(|r| r == "end_turn" || r == "stop_sequence");

        Ok(GenerateResponse {
            provider_replay: None,
            text,
            tool_calls,
            tool_results: Vec::new(),
            is_finished,
            truncated: response.stop_reason.as_deref() == Some("max_tokens"),
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
            usage,
            model_used: None, // set by caller (generate_text / generate_text_with_tools_streaming)
        })
    }

    // ------------------------------------------------------------------
    // Streaming
    // ------------------------------------------------------------------

    pub async fn stream_text(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> DriftProviderResult<Pin<Box<dyn Stream<Item = Result<String, DriftProviderError>> + Send>>>
    {
        let request = self.build_request(messages, tools, true, max_tokens, temperature);
        let url = self.messages_url();

        let client = self.build_http_client()?;
        let resp = crate::retry::send_with_retry(&crate::RetryConfig::default(), || {
            self.add_headers(
                client.post(&url).header("content-type", "application/json").json(&request),
            )
        })
        .await
        .map_err(|e| DriftProviderError::InitializationError(format!("HTTP error: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.map_err(|e| {
                DriftProviderError::InitializationError(format!("Failed to read response: {e}"))
            })?;
            let mut details = format!("API error: {status} - {body}");
            if status == reqwest::StatusCode::BAD_REQUEST
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                details.push_str("\n\n");
                details.push_str(Self::BETA_UPDATE_HINT);
            }
            return Err(DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
                details,
                status_code: Some(status),
            }));
        }

        let byte_stream = resp.bytes_stream();
        let mapped_stream = byte_stream
            .map(|bytes_result| {
                bytes_result.map_err(|e| {
                    DriftProviderError::InitializationError(format!("Stream error: {e}"))
                })
            })
            .scan(SseParserState::default(), |state, bytes| {
                let bytes = match bytes {
                    Ok(b) => b,
                    Err(e) => return futures::future::ready(Some(vec![Err(e)])),
                };

                state.buffer.extend_from_slice(&bytes);

                let mut results = Vec::new();
                while let Some((event, data)) = parse_next_sse_event(&mut state.buffer) {
                    if let Some(text) = handle_sse_event(&event, &data) {
                        results.push(Ok(text));
                    }
                }

                futures::future::ready(Some(results))
            })
            .flat_map(futures::stream::iter);

        Ok(Box::pin(mapped_stream))
    }

    /// Streaming counterpart of `generate_text`. Forwards text + thinking
    /// deltas to `sink` and returns the aggregated response.
    pub(crate) async fn generate_text_with_tools_streaming(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
        sink: tokio::sync::mpsc::UnboundedSender<crate::StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        let request = self.build_request(messages, tools, true, max_tokens, temperature);
        let url = self.messages_url();

        let client = self.build_http_client()?;
        // Held across the entire streamed round-trip (request send through
        // final SSE event), not just until headers arrive: the user's
        // explicit ask was "at most one in-flight request to this token at
        // a time", and a streaming generation's own body IS the request
        // still being serviced from the provider's perspective for its
        // whole duration.
        let _lock_guard = self.acquire_concurrency_lock().await?;
        let sent_at = self.log_request_start("generate_text_with_tools_streaming");
        let resp = crate::retry::send_with_retry(&crate::RetryConfig::default(), || {
            self.add_headers(
                client.post(&url).header("content-type", "application/json").json(&request),
            )
        })
        .await
        .map_err(|e| DriftProviderError::InitializationError(format!("HTTP error: {e}")))?;

        let status = resp.status();
        self.log_response_headers(status, sent_at, resp.headers());
        let model_used = request.model.clone();
        if !status.is_success() {
            let body = resp.text().await.map_err(|e| {
                DriftProviderError::InitializationError(format!("Failed to read response: {e}"))
            })?;
            let body_snippet: String = body.chars().take(300).collect();
            tracing::info!(%body_snippet, "API error response (streaming)");
            let mut details = format!("API error: {status} - {body}");
            if status == reqwest::StatusCode::BAD_REQUEST
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                details.push_str("\n\n");
                details.push_str(Self::BETA_UPDATE_HINT);
            }
            return Err(DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
                details,
                status_code: Some(status),
            }));
        }

        let byte_stream = resp.bytes_stream().map(|r| {
            r.map_err(|e| DriftProviderError::InitializationError(format!("Stream error: {e}")))
        });
        let mut out = Self::aggregate_sse_stream(Box::pin(byte_stream), &sink)
            .await
            .map_err(|e| e.with_refusal_model(&model_used))?;
        out.model_used = Some(model_used);
        Ok(out)
    }

    /// Aggregates an Anthropic SSE byte stream into a GenerateResponse while
    /// forwarding text/reasoning deltas to `sink`.
    pub(crate) async fn aggregate_sse_stream(
        mut byte_stream: Pin<
            Box<dyn Stream<Item = Result<bytes::Bytes, DriftProviderError>> + Send>,
        >,
        sink: &tokio::sync::mpsc::UnboundedSender<crate::StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        let mut state = SseParserState::default();
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut open_tool: Option<(String, String, String)> = None;
        let mut usage: Option<crate::TokenUsage> = None;
        let mut stop_reason: Option<String> = None;

        tracing::debug!("aggregate_sse_stream (native): stream started");

        while let Some(bytes) = byte_stream.next().await {
            let bytes = bytes?;
            state.buffer.extend_from_slice(&bytes);
            while let Some((event, data)) = parse_next_sse_event(&mut state.buffer) {
                match event.as_str() {
                    "message_start" => {
                        tracing::debug!(
                            data = truncate_for_log(&data, 200),
                            "aggregate_sse_stream: message_start received"
                        );
                        if let Ok(ms) = serde_json::from_str::<SseMessageStart>(&data)
                            && let Some(u) = ms.message.usage
                        {
                            usage = Some(crate::TokenUsage {
                                input_tokens: u.input_tokens as u64,
                                output_tokens: u.output_tokens as u64,
                                cache_read_tokens: u.cache_read_input_tokens as u64,
                                cache_creation_tokens: u.cache_creation_input_tokens as u64,
                            });
                        }
                    }
                    "message_delta" => {
                        if let Ok(md) = serde_json::from_str::<SseMessageDelta>(&data) {
                            if let Some(reason) = md.delta.stop_reason {
                                tracing::debug!(
                                    stop_reason = reason.as_str(),
                                    "aggregate_sse_stream: stop_reason received"
                                );
                                stop_reason = Some(reason);
                            }
                            if let Some(out) = md.usage {
                                let entry = usage.get_or_insert_with(Default::default);
                                entry.output_tokens = out.output_tokens as u64;
                                // Anthropic's own API only ever populates
                                // output_tokens here; input/cache counts are
                                // final as of message_start and never revised.
                                // Some compatible endpoints instead finalize
                                // cache counts in this event, so merge any
                                // present fields defensively (see
                                // anthropic_compat's identical handling).
                                if let Some(input_tokens) = out.input_tokens {
                                    entry.input_tokens = input_tokens as u64;
                                }
                                if let Some(cache_creation) = out.cache_creation_input_tokens {
                                    entry.cache_creation_tokens = cache_creation as u64;
                                }
                                if let Some(cache_read) = out.cache_read_input_tokens {
                                    entry.cache_read_tokens = cache_read as u64;
                                }
                            }
                        }
                    }
                    "message_stop" => {
                        tracing::debug!("aggregate_sse_stream: message_stop received");
                    }
                    "error" => {
                        return Err(DriftProviderError::InitializationError(format!(
                            "SSE error event from provider: {data}"
                        )));
                    }
                    _ => {}
                }
                match classify_sse_delta(&event, &data) {
                    Some(SseDelta::Text(t)) => {
                        let _ = sink.send(crate::StreamDelta::Text(t.clone()));
                        text.push_str(&t);
                    }
                    Some(SseDelta::Reasoning(r)) => {
                        let _ = sink.send(crate::StreamDelta::Reasoning(r.clone()));
                        reasoning.push_str(&r);
                    }
                    Some(SseDelta::ToolUseStart { id, name }) => {
                        open_tool = Some((id, name, String::new()));
                    }
                    Some(SseDelta::ToolInputJson(partial)) => {
                        let _ = sink.send(crate::StreamDelta::Activity);
                        if let Some((_, _, ref mut json)) = open_tool {
                            json.push_str(&partial);
                        }
                    }
                    Some(SseDelta::BlockStop) => {
                        if let Some((id, name, json)) = open_tool.take() {
                            let arguments =
                                serde_json::from_str(&json).unwrap_or(serde_json::Value::Null);
                            tool_calls.push(ToolCall { name, arguments, id: Some(id) });
                        }
                    }
                    None => {}
                }
            }
        }

        // A refusal can arrive with HTTP 200, even after partial content.
        // Never pass its tool calls to the execution loop.
        if stop_reason.as_deref() == Some("refusal") {
            return Err(DriftProviderError::ProviderRefusal { usage, model: None });
        }

        crate::check_max_tokens(stop_reason.as_deref(), &text, &tool_calls, &usage)?;

        Ok(GenerateResponse {
            provider_replay: None,
            text,
            tool_calls,
            tool_results: Vec::new(),
            is_finished: true,
            truncated: stop_reason.as_deref() == Some("max_tokens"),
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
            usage,
            model_used: None, // set by caller
        })
    }
}

// ---------------------------------------------------------------------------
// Standalone request-building helpers
// ---------------------------------------------------------------------------

/// Converts aisdk assistant content to native Anthropic request blocks.
/// Same logic as `AnthropicCompatClient::assistant_content_blocks` but returns
/// `Vec<NativeRequestBlock>`.
fn native_assistant_content_blocks(
    content: &aisdk::core::language_model::LanguageModelResponseContentType,
    synth_counter: &mut usize,
    synthesized_ids: &mut std::collections::VecDeque<String>,
) -> Vec<NativeRequestBlock> {
    use aisdk::core::language_model::LanguageModelResponseContentType as C;

    let text_block = |text: &str| {
        (!text.is_empty())
            .then(|| NativeRequestBlock::Text { text: text.to_string(), cache_control: None })
    };
    let tool_use_block =
        |info: &aisdk::core::tools::ToolCallInfo,
         synth_counter: &mut usize,
         synthesized_ids: &mut std::collections::VecDeque<String>| {
            let id = if info.tool.id.is_empty() {
                *synth_counter += 1;
                let id = format!("toolu_drift_native_{synth_counter}");
                synthesized_ids.push_back(id.clone());
                id
            } else {
                info.tool.id.clone()
            };
            NativeRequestBlock::ToolUse {
                id,
                name: info.tool.name.clone(),
                input: info.input.clone(),
                cache_control: None,
            }
        };

    match content {
        C::Text(t) => text_block(t).into_iter().collect(),
        C::ToolCall(info) => vec![tool_use_block(info, synth_counter, synthesized_ids)],
        C::Reasoning { content, .. } => text_block(content).into_iter().collect(),
        C::ReasonedResponse { reasoning, text, tool_calls, .. } => {
            let mut blocks: Vec<NativeRequestBlock> =
                text_block(reasoning).into_iter().chain(text_block(text)).collect();
            blocks.extend(
                tool_calls.iter().map(|tc| tool_use_block(tc, synth_counter, synthesized_ids)),
            );
            blocks
        }
        C::NotSupported(_) => Vec::new(),
    }
}

/// Appends `blocks` to the trailing message when it already has the same role
/// (merging consecutive same-role turns into one multi-block message).
fn push_or_merge_native_blocks(
    messages: &mut Vec<NativeMessage>,
    role: &str,
    blocks: Vec<NativeRequestBlock>,
) {
    if let Some(last) = messages.last_mut()
        && last.role == role
        && let NativeMessageContent::Blocks(existing) = &mut last.content
    {
        existing.extend(blocks);
        return;
    }
    messages.push(NativeMessage {
        role: role.to_string(),
        content: NativeMessageContent::Blocks(blocks),
    });
}

// ---------------------------------------------------------------------------
// SSE parsing functions (same algorithms as anthropic_compat.rs)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SseParserState {
    buffer: Vec<u8>,
}

#[derive(Debug, PartialEq, Eq)]
enum SseDelta {
    Text(String),
    Reasoning(String),
    ToolUseStart { id: String, name: String },
    ToolInputJson(String),
    BlockStop,
}

fn parse_next_sse_event(buffer: &mut Vec<u8>) -> Option<(String, String)> {
    loop {
        let mut block_end = None;
        let mut i = 0;
        while i < buffer.len().saturating_sub(1) {
            if buffer[i] == b'\n' {
                if buffer[i + 1] == b'\n' {
                    block_end = Some(i + 2);
                    break;
                }
                if i + 2 < buffer.len() && buffer[i + 1] == b'\r' && buffer[i + 2] == b'\n' {
                    block_end = Some(i + 3);
                    break;
                }
            }
            i += 1;
        }
        let block_end = block_end?;

        let mut event_name = String::new();
        let mut data = String::new();
        let mut event_found = false;
        let mut data_found = false;
        {
            let event_str = String::from_utf8_lossy(&buffer[..block_end]);
            for line in event_str.split('\n') {
                if let Some(rest) = line.strip_prefix("event:") {
                    event_name = rest.trim().to_string();
                    event_found = true;
                } else if let Some(rest) = line.strip_prefix("data:") {
                    data.push_str(rest.trim());
                    data_found = true;
                }
            }
        }

        buffer.drain(..block_end);

        if event_found && data_found {
            return Some((event_name, data));
        }
    }
}

fn handle_sse_event(event: &str, data: &str) -> Option<String> {
    match event {
        "content_block_delta" => {
            #[derive(Debug, Default, Deserialize)]
            struct SseContentBlockDelta {
                #[serde(default)]
                delta: SseTextDelta,
            }
            #[derive(Debug, Default, Deserialize)]
            struct SseTextDelta {
                #[serde(default)]
                text: String,
            }

            if let Ok(delta) = serde_json::from_str::<SseContentBlockDelta>(data)
                && !delta.delta.text.is_empty()
            {
                return Some(delta.delta.text);
            }
            None
        }
        "message_start"
        | "content_block_start"
        | "content_block_stop"
        | "message_delta"
        | "message_stop"
        | "ping" => None,
        _ => None,
    }
}

fn classify_sse_delta(event: &str, data: &str) -> Option<SseDelta> {
    #[derive(Debug, Default, Deserialize)]
    struct SseDeltaEnvelope {
        #[serde(default)]
        delta: SseDeltaInner,
        #[serde(default)]
        content_block: SseContentBlockStart,
    }

    #[derive(Debug, Default, Deserialize)]
    struct SseDeltaInner {
        #[serde(default, rename = "type")]
        kind: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        thinking: String,
        #[serde(default)]
        partial_json: String,
    }

    #[derive(Debug, Default, Deserialize)]
    struct SseContentBlockStart {
        #[serde(default, rename = "type")]
        kind: String,
        #[serde(default)]
        id: String,
        #[serde(default)]
        name: String,
    }

    match event {
        "content_block_start" => {
            let env: SseDeltaEnvelope = match serde_json::from_str(data) {
                Ok(env) => env,
                Err(e) => {
                    tracing::debug!(
                        event,
                        error = %e,
                        data = truncate_for_log(data, 200),
                        "dropping SSE event: failed to parse content_block_start"
                    );
                    return None;
                }
            };
            if env.content_block.kind == "tool_use" {
                return Some(SseDelta::ToolUseStart {
                    id: env.content_block.id,
                    name: env.content_block.name,
                });
            }
            tracing::debug!(
                event,
                kind = env.content_block.kind.as_str(),
                "dropping content_block_start: not a tool_use block"
            );
            None
        }
        "content_block_delta" => {
            let env: SseDeltaEnvelope = match serde_json::from_str(data) {
                Ok(env) => env,
                Err(e) => {
                    tracing::debug!(
                        event,
                        error = %e,
                        data = truncate_for_log(data, 200),
                        "dropping SSE event: failed to parse content_block_delta"
                    );
                    return None;
                }
            };
            match env.delta.kind.as_str() {
                "text_delta" if !env.delta.text.is_empty() => Some(SseDelta::Text(env.delta.text)),
                "thinking_delta" if !env.delta.thinking.is_empty() => {
                    Some(SseDelta::Reasoning(env.delta.thinking))
                }
                "input_json_delta" => Some(SseDelta::ToolInputJson(env.delta.partial_json)),
                other => {
                    tracing::debug!(
                        event,
                        kind = other,
                        data = truncate_for_log(data, 200),
                        "dropping SSE event: unhandled delta kind"
                    );
                    None
                }
            }
        }
        "content_block_stop" => Some(SseDelta::BlockStop),
        other => {
            tracing::debug!(
                event = other,
                data = truncate_for_log(data, 200),
                "dropping SSE event: unhandled event type"
            );
            None
        }
    }
}

// ---------------------------------------------------------------------------
// SSE envelope types (top-level deserialization targets)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
struct SseMessageStart {
    message: SseMessageStartInner,
}

#[derive(Debug, Default, Deserialize)]
struct SseMessageStartInner {
    #[serde(default)]
    usage: Option<NativeUsage>,
}

#[derive(Debug, Default, Deserialize)]
struct SseMessageDelta {
    #[serde(default)]
    usage: Option<SseOutputUsage>,
    #[serde(default)]
    delta: SseMessageDeltaInner,
}

#[derive(Debug, Default, Deserialize)]
struct SseMessageDeltaInner {
    #[serde(default)]
    stop_reason: Option<String>,
}

/// `message_delta.usage` on the wire. Anthropic's own API only ever populates
/// `output_tokens` here (input/cache counts are final as of `message_start`
/// and never revised). Some Anthropic-compatible endpoints instead finalize
/// cache counts in this event; all fields are therefore optional and merged
/// defensively rather than assumed absent (see anthropic_compat's identical
/// struct/handling, verified against kimi).
#[derive(Debug, Default, Deserialize)]
struct SseOutputUsage {
    #[serde(default)]
    input_tokens: Option<usize>,
    #[serde(default)]
    output_tokens: usize,
    #[serde(default)]
    cache_creation_input_tokens: Option<usize>,
    #[serde(default)]
    cache_read_input_tokens: Option<usize>,
}

// ---------------------------------------------------------------------------
// Request types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub(crate) struct NativeRequest {
    pub model: String,
    pub max_tokens: u32,
    pub messages: Vec<NativeMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<SystemBlock>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<NativeTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(flatten)]
    pub thinking_fields: serde_json::Map<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
}

#[derive(Debug, Serialize)]
pub(crate) struct NativeMessage {
    pub role: String,
    pub content: NativeMessageContent,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum NativeMessageContent {
    #[allow(dead_code)]
    Text(String),
    Blocks(Vec<NativeRequestBlock>),
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type")]
pub(crate) enum NativeRequestBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// Inline base64 image content, e.g. from `UserMessage::media` or a
    /// vision-capable tool's `ToolResultInfo::media`.
    #[serde(rename = "image")]
    Image {
        source: NativeImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        id: String,
        name: String,
        input: serde_json::Value,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        content: NativeToolResultContent,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

/// A `tool_result` block's `content`: plain text (the common case) or a list
/// of text/image blocks, letting a vision-capable tool (e.g. `media_read`)
/// embed an image directly in its result.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(untagged)]
pub(crate) enum NativeToolResultContent {
    Text(String),
    Blocks(Vec<NativeToolResultBlock>),
}

impl From<String> for NativeToolResultContent {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

/// A single block inside a `tool_result`'s `content` array. Narrower than
/// [`NativeRequestBlock`] -- Anthropic's `tool_result.content` only accepts
/// `text`/`image`, not nested `tool_result`/`tool_use` blocks.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type")]
pub(crate) enum NativeToolResultBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image { source: NativeImageSource },
}

/// A base64-encoded image source, mirroring Anthropic's `image` content
/// block shape: `{"type": "base64", "media_type": "...", "data": "..."}`.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct NativeImageSource {
    #[serde(rename = "type")]
    pub source_type: String,
    pub media_type: String,
    pub data: String,
}

impl NativeImageSource {
    pub fn base64(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self { source_type: "base64".to_string(), media_type: media_type.into(), data: data.into() }
    }
}

#[derive(Debug, Serialize)]
pub(crate) struct SystemBlock {
    #[serde(rename = "type")]
    pub(crate) block_type: String,
    pub(crate) text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cache_control: Option<CacheControl>,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct CacheControl {
    #[serde(rename = "type")]
    pub(crate) cc_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) ttl: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scope: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct NativeTool {
    pub name: String,
    pub description: String,
    pub input_schema: schemars::Schema,
}

// ---------------------------------------------------------------------------
// Response types — all optional fields have #[serde(default)]
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
pub(crate) struct NativeResponse {
    #[serde(default)]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub content: Vec<NativeContentBlock>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub stop_sequence: Option<String>,
    #[serde(default)]
    pub usage: NativeUsage,
}

#[allow(dead_code)]
#[derive(Debug, Default, Deserialize)]
pub(crate) struct NativeUsage {
    #[serde(default)]
    pub input_tokens: usize,
    #[serde(default)]
    pub output_tokens: usize,
    #[serde(default)]
    pub cache_creation_input_tokens: usize,
    #[serde(default)]
    pub cache_read_input_tokens: usize,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
pub(crate) enum NativeContentBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        #[serde(default)]
        signature: String,
    },
    #[serde(rename = "redacted_thinking")]
    RedactedThinking {
        #[serde(default)]
        data: String,
    },
    #[serde(rename = "tool_use")]
    ToolUse {
        #[serde(default)]
        id: String,
        #[serde(default)]
        name: String,
        #[serde(default)]
        input: serde_json::Value,
    },
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ========================================================================
    // Request/response diagnostic logging tests
    // ========================================================================
    //
    // These only prove `log_request_start`/`log_response_headers` never
    // panic regardless of which rate-limit headers a response does or
    // doesn't carry -- the actual diagnostic value (correlating a 429
    // against `anthropic-ratelimit-*`/`retry-after` and other concurrent
    // sessions' own logged timestamps) only pays off once a real 429 is
    // captured in the wild, which is exactly the gap this logging closes:
    // previously none of this was ever read at all, so there was nothing
    // to correlate a rejection against beyond the bare error text.

    #[test]
    fn log_request_start_returns_an_instant_and_does_not_panic() {
        let client = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token".into(),
            "claude-sonnet-4-5".into(),
        );
        let before = std::time::Instant::now();
        let sent_at = client.log_request_start("generate_text");
        assert!(sent_at >= before);
    }

    #[test]
    fn log_response_headers_handles_a_response_with_no_rate_limit_headers() {
        let client = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token".into(),
            "claude-sonnet-4-5".into(),
        );
        let sent_at = std::time::Instant::now();
        let headers = reqwest::header::HeaderMap::new();
        // Must not panic even though every header lookup misses.
        client.log_response_headers(reqwest::StatusCode::OK, sent_at, &headers);
    }

    #[test]
    fn log_response_headers_handles_a_429_with_full_rate_limit_headers() {
        let client = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token".into(),
            "claude-sonnet-4-5".into(),
        );
        let sent_at = std::time::Instant::now();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("anthropic-ratelimit-requests-limit", "50".parse().unwrap());
        headers.insert("anthropic-ratelimit-requests-remaining", "0".parse().unwrap());
        headers
            .insert("anthropic-ratelimit-requests-reset", "2026-01-01T00:00:00Z".parse().unwrap());
        headers.insert("retry-after", "30".parse().unwrap());
        headers.insert("request-id", "req_test123".parse().unwrap());
        // Must not panic with every header present.
        client.log_response_headers(reqwest::StatusCode::TOO_MANY_REQUESTS, sent_at, &headers);
    }

    // ========================================================================
    // Constructor tests
    // ========================================================================

    #[test]
    fn new_generates_unique_session_ids() {
        let c1 = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token1".into(),
            "claude-sonnet-4-5".into(),
        );
        let c2 = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token2".into(),
            "claude-sonnet-4-5".into(),
        );
        assert_ne!(c1.session_id, c2.session_id);
    }

    #[test]
    fn session_id_is_valid_uuid() {
        let client = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token".into(),
            "claude-sonnet-4-5".into(),
        );
        uuid::Uuid::parse_str(&client.session_id).expect("session_id must be a valid UUID v4");
    }

    #[test]
    fn default_anthropic_beta_uses_model_specific_value() {
        // Sonnet models get base + sonnet-specific beta headers.
        let client = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token".into(),
            "claude-sonnet-4-5".into(),
        );
        assert!(
            client.anthropic_beta.contains("claude-code-20250219"),
            "sonnet model should get sonnet-specific beta, got: {}",
            client.anthropic_beta
        );

        // Haiku models get base + haiku-specific beta headers.
        let haiku_client = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token".into(),
            "claude-haiku-4-5".into(),
        );
        assert!(
            haiku_client.anthropic_beta.contains("structured-outputs-2025-12-15"),
            "haiku model should get haiku-specific beta, got: {}",
            haiku_client.anthropic_beta
        );
    }

    #[test]
    fn custom_anthropic_beta_overrides_default() {
        let client = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token".into(),
            "claude-sonnet-4-5".into(),
        )
        .with_anthropic_beta("custom-beta-1,custom-beta-2".into());
        assert_eq!(client.anthropic_beta, "custom-beta-1,custom-beta-2");
    }

    #[test]
    fn profile_and_system_identity_builders_override_defaults() {
        let client = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token".into(),
            "claude-opus-5-5".into(),
        );
        assert_eq!(
            client.profile.system_identity.as_deref(),
            Some(AnthropicNativeClient::CLAUDE_CODE_IDENTITY)
        );
        assert!(client.anthropic_beta.contains("claude-code-20250219"));

        let custom_client = client.clone().with_system_identity(None);
        assert!(custom_client.profile.system_identity.is_none());

        let mut custom_profile = crate::claude_code::ClaudeCodeProfile::default();
        custom_profile.cc_version = "2.1.500".into();
        let profiled = client.with_profile(custom_profile);
        assert_eq!(profiled.profile.cc_version, "2.1.500");
    }

    #[test]
    fn name_includes_model() {
        let client = AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token".into(),
            "claude-sonnet-4-5".into(),
        );
        assert!(client.name().contains("claude-sonnet-4-5"));
        assert!(client.name().starts_with("anthropic_native/"));
    }

    #[test]
    fn default_max_tokens_is_16384() {
        assert_eq!(AnthropicNativeClient::DEFAULT_MAX_TOKENS, 16384);
    }

    #[test]
    fn beta_update_hint_is_non_empty() {
        assert!(!AnthropicNativeClient::BETA_UPDATE_HINT.is_empty());
        assert!(AnthropicNativeClient::BETA_UPDATE_HINT.contains("OAuth"));
    }

    // ========================================================================
    // Serialization tests
    // ========================================================================

    #[test]
    fn native_request_with_system_serializes_as_array_with_cache_control() {
        let request = NativeRequest {
            thinking_fields: Default::default(),
            model: "claude-sonnet-4-5".into(),
            max_tokens: 1024,
            messages: vec![],
            system: Some(vec![SystemBlock {
                block_type: "text".into(),
                text: "You are helpful.".into(),
                cache_control: Some(CacheControl {
                    cc_type: "ephemeral".into(),
                    ttl: None,
                    scope: None,
                }),
            }]),
            stream: Some(false),
            tools: None,
            temperature: None,
            top_p: None,
            top_k: None,
        };

        let json = serde_json::to_value(&request).expect("request serializes");
        let system = &json["system"];
        assert!(system.is_array(), "system must be an array, got: {system}");
        let block = &system[0];
        assert_eq!(block["type"], "text");
        assert_eq!(block["text"], "You are helpful.");
        assert_eq!(block["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn native_request_without_system_omits_field() {
        let request = NativeRequest {
            thinking_fields: Default::default(),
            model: "claude-sonnet-4-5".into(),
            max_tokens: 1024,
            messages: vec![],
            system: None,
            stream: Some(false),
            tools: None,
            temperature: None,
            top_p: None,
            top_k: None,
        };

        let json = serde_json::to_value(&request).expect("request serializes");
        assert!(json.get("system").is_none(), "system field must be absent");
    }

    #[test]
    fn native_message_with_blocks_serializes_with_type_tags() {
        let msg = NativeMessage {
            role: "assistant".into(),
            content: NativeMessageContent::Blocks(vec![
                NativeRequestBlock::Text { text: "Hello".into(), cache_control: None },
                NativeRequestBlock::ToolUse {
                    id: "toolu_01".into(),
                    name: "search".into(),
                    input: serde_json::json!({"q": "rust"}),
                    cache_control: None,
                },
            ]),
        };

        let json = serde_json::to_value(&msg).expect("message serializes");
        assert_eq!(json["role"], "assistant");
        let blocks = json["content"].as_array().expect("content is an array");
        assert_eq!(blocks[0]["type"], "text");
        assert_eq!(blocks[0]["text"], "Hello");
        assert_eq!(blocks[1]["type"], "tool_use");
        assert_eq!(blocks[1]["name"], "search");
    }

    // ========================================================================
    // Deserialization tests
    // ========================================================================

    #[test]
    fn native_response_parses_all_block_types() {
        let json = serde_json::json!({
            "id": "msg_01",
            "model": "claude-sonnet-4-5",
            "stop_reason": "end_turn",
            "content": [
                {"type": "text", "text": "Hello!"},
                {"type": "thinking", "thinking": "Hmm...", "signature": "sig123"},
                {"type": "redacted_thinking", "data": "redacted"},
                {"type": "tool_use", "id": "toolu_01", "name": "search", "input": {"q": "rust"}}
            ],
            "usage": {"input_tokens": 100, "output_tokens": 50}
        });

        let resp: NativeResponse = serde_json::from_value(json).expect("response deserializes");
        assert_eq!(resp.id, "msg_01");
        assert_eq!(resp.content.len(), 4);

        match &resp.content[0] {
            NativeContentBlock::Text { text } => assert_eq!(text, "Hello!"),
            other => panic!("expected Text, got {other:?}"),
        }
        match &resp.content[1] {
            NativeContentBlock::Thinking { thinking, signature } => {
                assert_eq!(thinking, "Hmm...");
                assert_eq!(signature, "sig123");
            }
            other => panic!("expected Thinking, got {other:?}"),
        }
        match &resp.content[2] {
            NativeContentBlock::RedactedThinking { data } => assert_eq!(data, "redacted"),
            other => panic!("expected RedactedThinking, got {other:?}"),
        }
        match &resp.content[3] {
            NativeContentBlock::ToolUse { id, name, input } => {
                assert_eq!(id, "toolu_01");
                assert_eq!(name, "search");
                assert_eq!(input, &serde_json::json!({"q": "rust"}));
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn native_response_handles_null_content() {
        let json = serde_json::json!({
            "id": "msg_01",
            "model": "claude-sonnet-4-5",
            "content": null,
            "usage": {}
        });

        let resp: NativeResponse = serde_json::from_value(json).expect("null content deserializes");
        assert!(resp.content.is_empty());
    }

    #[test]
    fn native_response_handles_missing_fields() {
        let json = serde_json::json!({});

        let resp: NativeResponse =
            serde_json::from_value(json).expect("empty response deserializes");
        assert!(resp.id.is_empty());
        assert!(resp.content.is_empty());
        assert!(resp.model.is_empty());
        assert!(resp.stop_reason.is_none());
    }

    // ========================================================================
    // build_request tests
    // ========================================================================

    fn make_client() -> AnthropicNativeClient {
        AnthropicNativeClient::new(
            "https://api.anthropic.com".into(),
            "oat-token".into(),
            "claude-sonnet-4-5".into(),
        )
    }

    #[test]
    fn build_request_system_is_always_array_with_cache_control() {
        use aisdk::core::messages::{Message, SystemMessage};

        let client = make_client();
        let messages: Messages = vec![Message::System(SystemMessage::new("Be helpful."))];

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");

        let system = &json["system"];
        assert!(system.is_array());
        // [0] billing header – no cache_control
        assert_eq!(system[0]["type"], "text");
        assert!(system[0]["text"].as_str().unwrap().starts_with("x-anthropic-billing-header:"));
        assert!(system[0].get("cache_control").is_none());
        // [1] identity – no cache_control
        assert_eq!(system[1]["type"], "text");
        assert!(system[1].get("cache_control").is_none());
        // [2] main instructions – bridged (see IDENTITY_BRIDGE) and prefixed
        // ahead of the actual content, with cache_control at global scope.
        assert_eq!(system[2]["type"], "text");
        let instructions = system[2]["text"].as_str().expect("instructions text");
        assert!(instructions.starts_with(AnthropicNativeClient::IDENTITY_BRIDGE));
        assert!(instructions.ends_with("Be helpful."));
        assert_eq!(system[2]["cache_control"]["type"], "ephemeral");
        assert_eq!(system[2]["cache_control"]["scope"], "global");
    }

    #[test]
    fn build_request_no_system_field_absent() {
        let client = make_client();
        let messages = Messages::new();

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");

        assert!(json.get("system").is_none());
    }

    #[test]
    fn build_request_max_tokens_default_and_explicit() {
        let client = make_client();
        let messages = Messages::new();

        // Default
        let request = client.build_request(&messages, None, false, None, None);
        assert_eq!(request.max_tokens, AnthropicNativeClient::DEFAULT_MAX_TOKENS);
        let json = serde_json::to_value(&request).expect("request serializes");
        assert_eq!(
            json["max_tokens"],
            serde_json::json!(AnthropicNativeClient::DEFAULT_MAX_TOKENS)
        );

        // Explicit
        let request = client.build_request(&messages, None, false, Some(8192), None);
        assert_eq!(request.max_tokens, 8192);
    }

    #[test]
    fn build_request_stream_flag() {
        let client = make_client();
        let messages = Messages::new();

        let request = client.build_request(&messages, None, true, None, None);
        assert_eq!(request.stream, Some(true));

        let request = client.build_request(&messages, None, false, None, None);
        assert_eq!(request.stream, Some(false));
    }

    #[test]
    fn build_request_assistant_tool_calls_become_tool_use_blocks() {
        use aisdk::core::language_model::LanguageModelResponseContentType as C;
        use aisdk::core::messages::{AssistantMessage, Message, UserMessage};
        use aisdk::core::tools::ToolCallInfo;

        let client = make_client();

        let mut info = ToolCallInfo::new("get_weather");
        info.id("call-1");
        info.input(serde_json::json!({"city": "SF"}));

        let messages: Messages = vec![
            Message::User(UserMessage::new("weather?")),
            Message::Assistant(AssistantMessage::new(C::ToolCall(info), None)),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        let assistant = request
            .messages
            .iter()
            .find(|m| m.role == "assistant")
            .expect("assistant message must be present");
        let json = serde_json::to_value(&assistant.content).expect("content serializes");
        let blocks = json.as_array().expect("assistant content is a block array");
        assert!(!blocks.is_empty());
        assert!(blocks.iter().any(|b| b["type"] == "tool_use" && b["name"] == "get_weather"));
    }

    #[test]
    fn build_request_tool_results_become_tool_result_blocks() {
        use aisdk::core::language_model::LanguageModelResponseContentType as C;
        use aisdk::core::messages::{AssistantMessage, Message};
        use aisdk::core::tools::{ToolCallInfo, ToolDetails, ToolResultInfo};

        let client = make_client();

        let mut info = ToolCallInfo::new("read");
        info.id("call-9");
        info.input(serde_json::json!({"path": "/tmp/x"}));

        let messages: Messages = vec![
            Message::Assistant(AssistantMessage::new(C::ToolCall(info), None)),
            Message::Tool(ToolResultInfo {
                tool: ToolDetails { name: "read".into(), id: "call-9".into() },
                output: Ok(serde_json::json!({"content": "file body"})),
                ..Default::default()
            }),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        let user_msg = &request.messages[1];
        assert_eq!(user_msg.role, "user");
        let json = serde_json::to_value(&user_msg.content).expect("content serializes");
        let blocks = json.as_array().expect("tool result content is a block array");
        assert_eq!(blocks[0]["type"], "tool_result");
        assert_eq!(blocks[0]["tool_use_id"], "call-9");
    }

    #[test]
    fn build_request_user_message_with_image_media_emits_image_then_text_blocks() {
        use aisdk::core::messages::{MediaContent, Message, UserMessage};

        let client = make_client();
        let messages: Messages = vec![Message::User(UserMessage::with_media(
            "what is this?",
            vec![MediaContent::new("aGVsbG8=", "image/png")],
        ))];

        let request = client.build_request(&messages, None, false, None, None);
        let user_msg = &request.messages[0];
        let json = serde_json::to_value(&user_msg.content).expect("content serializes");
        let blocks = json.as_array().expect("block array");
        assert_eq!(blocks.len(), 2, "image block + text block");
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["source"]["type"], "base64");
        assert_eq!(blocks[0]["source"]["media_type"], "image/png");
        assert_eq!(blocks[0]["source"]["data"], "aGVsbG8=");
        assert_eq!(blocks[1]["type"], "text");
        assert_eq!(blocks[1]["text"], "what is this?");
    }

    #[test]
    fn build_request_tool_result_with_image_media_embeds_image_block() {
        use aisdk::core::messages::MediaContent;
        use aisdk::core::messages::Message;
        use aisdk::core::tools::{ToolDetails, ToolResultInfo};

        let client = make_client();
        let messages: Messages = vec![Message::Tool(ToolResultInfo {
            tool: ToolDetails { name: "media_read".into(), id: "call-1".into() },
            output: Ok(serde_json::json!({"path": "photo.png"})),
            media: vec![MediaContent::new("aW1hZ2U=", "image/jpeg")],
        })];

        let request = client.build_request(&messages, None, false, None, None);
        let user_msg = &request.messages[0];
        let json = serde_json::to_value(&user_msg.content).expect("content serializes");
        let blocks = json.as_array().expect("block array");
        assert_eq!(blocks[0]["type"], "tool_result");
        let inner = blocks[0]["content"].as_array().expect("tool_result content is a block array");
        assert_eq!(inner.len(), 2, "text block + image block");
        assert_eq!(inner[0]["type"], "text");
        assert_eq!(inner[1]["type"], "image");
        assert_eq!(inner[1]["source"]["media_type"], "image/jpeg");
        assert_eq!(inner[1]["source"]["data"], "aW1hZ2U=");
    }

    #[test]
    fn build_request_consecutive_same_role_turns_merge() {
        use aisdk::core::language_model::LanguageModelResponseContentType as C;
        use aisdk::core::messages::{AssistantMessage, Message, UserMessage};
        use aisdk::core::tools::ToolCallInfo;

        let client = make_client();

        let mut info = ToolCallInfo::new("search");
        info.id("call-1");
        info.input(serde_json::json!({"q": "rust"}));

        let messages: Messages = vec![
            Message::User(UserMessage::new("check both")),
            Message::Assistant(AssistantMessage::new(C::Text("On it.".into()), None)),
            Message::Assistant(AssistantMessage::new(C::ToolCall(info), None)),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        assert_eq!(request.messages.len(), 2, "user + merged assistant");
        let blocks = serde_json::to_value(&request.messages[1].content).expect("serializes");
        assert_eq!(blocks.as_array().unwrap().len(), 2, "text + tool_use merged");
    }

    #[test]
    fn build_request_empty_assistant_skipped() {
        use aisdk::core::language_model::LanguageModelResponseContentType as C;
        use aisdk::core::messages::{AssistantMessage, Message, UserMessage};

        let client = make_client();
        let messages: Messages = vec![
            Message::User(UserMessage::new("hi")),
            Message::Assistant(AssistantMessage::new(C::Text(String::new()), None)),
            Message::Assistant(AssistantMessage::new(C::NotSupported("x".into()), None)),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        assert_eq!(request.messages.len(), 1, "empty assistant turns are skipped");
        assert_eq!(request.messages[0].role, "user");
    }

    #[test]
    fn build_request_tools_serialize_with_schema() {
        use aisdk::core::tools::Tool;
        use schemars::Schema;

        let client = make_client();
        let messages: Messages = vec![];

        let input_schema: Schema = serde_json::from_value(serde_json::json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Search query"}
            }
        }))
        .unwrap();

        let tool_list = ToolList::new(vec![Tool {
            name: "search".into(),
            description: "Search the web".into(),
            input_schema,
            execute: aisdk::core::tools::ToolExecute::from_sync(|_, _| Ok("ok".to_string())),
        }]);

        let request = client.build_request(&messages, Some(&tool_list), false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");

        let tools = json["tools"].as_array().expect("tools is an array");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "search");
        assert_eq!(tools[0]["description"], "Search the web");
        assert!(tools[0].get("input_schema").is_some());
    }

    #[test]
    fn build_request_reasoned_response_emits_text_blocks() {
        use aisdk::core::language_model::LanguageModelResponseContentType as C;
        use aisdk::core::messages::{AssistantMessage, Message};
        use aisdk::core::tools::ToolCallInfo;

        let client = make_client();

        let mut info = ToolCallInfo::new("search");
        info.id("call-1");
        info.input(serde_json::json!({}));

        let messages: Messages = vec![Message::Assistant(AssistantMessage::new(
            C::ReasonedResponse {
                reasoning: "let me think".into(),
                text: "answer".into(),
                tool_calls: vec![info],
                extensions: Default::default(),
            },
            None,
        ))];

        let request = client.build_request(&messages, None, false, None, None);
        let blocks = serde_json::to_value(&request.messages[0].content).expect("serializes");
        // Only the LAST block of the assistant message carries the cache
        // breakpoint (the cacheable prefix ends there); marking every block would
        // create redundant breakpoints and waste the 4-slot budget.
        assert_eq!(
            blocks,
            serde_json::json!([
                {"type": "text", "text": "let me think"},
                {"type": "text", "text": "answer"},
                {"type": "tool_use", "id": "call-1", "name": "search", "input": {}, "cache_control": {"type": "ephemeral", "ttl": "1h"}},
            ])
        );
    }

    #[test]
    fn build_request_developer_falls_back_to_system() {
        use aisdk::core::messages::Message;

        let client = make_client();
        let messages: Messages = vec![Message::Developer("dev msg".to_string())];

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");

        let system = &json["system"];
        assert!(system.is_array());
        // [0] billing header
        assert!(system[0]["text"].as_str().unwrap().starts_with("x-anthropic-billing-header:"));
        // [1] identity
        assert!(system[1].get("cache_control").is_none());
        // [2] dev msg, bridged (see IDENTITY_BRIDGE), with cache
        let text = system[2]["text"].as_str().expect("dev msg text");
        assert!(text.starts_with(AnthropicNativeClient::IDENTITY_BRIDGE));
        assert!(text.ends_with("dev msg"));
        assert_eq!(system[2]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn build_request_developer_does_not_override_existing_system() {
        use aisdk::core::messages::{Message, SystemMessage};

        let client = make_client();
        let messages: Messages = vec![
            Message::System(SystemMessage::new("system first")),
            Message::Developer("dev msg".to_string()),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");

        let system = &json["system"];
        assert!(system.is_array());
        // [2] contains the system message content (bridged), not the developer one
        let text = system[2]["text"].as_str().expect("system text");
        assert!(text.ends_with("system first"), "system message takes priority");
    }

    #[test]
    fn build_request_empty_tool_id_synthesizes_drift_native_id() {
        use aisdk::core::language_model::LanguageModelResponseContentType as C;
        use aisdk::core::messages::{AssistantMessage, Message};
        use aisdk::core::tools::{ToolCallInfo, ToolDetails, ToolResultInfo};

        let client = make_client();

        let mut info = ToolCallInfo::new("search");
        // Empty id triggers synthesis
        info.input(serde_json::json!({}));

        let messages: Messages = vec![
            Message::Assistant(AssistantMessage::new(C::ToolCall(info), None)),
            Message::Tool(ToolResultInfo {
                tool: ToolDetails { name: "search".into(), id: String::new() },
                output: Ok(serde_json::json!("done")),
                ..Default::default()
            }),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        let assistant_blocks =
            serde_json::to_value(&request.messages[0].content).expect("serializes");
        let minted = assistant_blocks[0]["id"].as_str().expect("id minted");
        assert!(minted.starts_with("toolu_drift_native_"), "placeholder id, got: {minted}");

        let user_blocks = serde_json::to_value(&request.messages[1].content).expect("serializes");
        assert_eq!(user_blocks[0]["tool_use_id"], minted, "result references the minted id");
    }

    // ========================================================================
    // response_to_generate_response tests
    // ========================================================================

    #[test]
    fn response_to_generate_response_text_and_tool_use() {
        let client = make_client();
        let response = NativeResponse {
            id: "msg_01".into(),
            content: vec![
                NativeContentBlock::Text { text: "Let me search.".into() },
                NativeContentBlock::ToolUse {
                    id: "toolu_01".into(),
                    name: "search".into(),
                    input: serde_json::json!({"q": "rust"}),
                },
            ],
            model: "claude-sonnet-4-5".into(),
            stop_reason: Some("tool_use".into()),
            stop_sequence: None,
            usage: NativeUsage::default(),
        };

        let result = client.response_to_generate_response(&response).unwrap();
        assert!(result.text.contains("Let me search."));
        assert_eq!(result.tool_calls.len(), 1);
        assert_eq!(result.tool_calls[0].name, "search");
    }

    #[test]
    fn response_to_generate_response_thinking_captured_as_reasoning_content() {
        let client = make_client();
        let response = NativeResponse {
            id: "msg_01".into(),
            content: vec![
                NativeContentBlock::Thinking {
                    thinking: "Let me think about this...".into(),
                    signature: "sig123".into(),
                },
                NativeContentBlock::Text { text: "Here is the answer.".into() },
            ],
            model: "claude-sonnet-4-5".into(),
            stop_reason: Some("end_turn".into()),
            stop_sequence: None,
            usage: NativeUsage::default(),
        };

        let result = client.response_to_generate_response(&response).unwrap();
        assert_eq!(result.reasoning_content.as_deref(), Some("Let me think about this..."));
        assert!(result.text.contains("Here is the answer."));
    }

    /// A `file_write` cut off mid-argument arrives without its `content`.
    #[test]
    fn a_tool_call_cut_off_at_max_tokens_is_never_returned_for_execution() {
        let client = make_client();
        let response = |content| NativeResponse {
            id: "msg_01".into(),
            content,
            model: "m".into(),
            stop_reason: Some("max_tokens".into()),
            stop_sequence: None,
            usage: NativeUsage::default(),
        };
        let cut = response(vec![
            NativeContentBlock::Text { text: "Writing it now.".into() },
            NativeContentBlock::ToolUse {
                id: "t".into(),
                name: "file_write".into(),
                input: serde_json::json!({"path": "a.py"}),
            },
        ]);
        let err = client.response_to_generate_response(&cut).unwrap_err();
        assert!(matches!(err, DriftProviderError::MaxTokensNoOutput { usage: Some(_), .. }));
        assert!(err.to_string().contains("`file_write` tool call was cut off"), "{err}");

        let empty = client.response_to_generate_response(&response(vec![])).unwrap_err();
        assert!(empty.to_string().contains("no visible output"), "{empty}");
    }

    #[test]
    fn response_to_generate_response_max_tokens_not_finished() {
        let client = make_client();
        let response = NativeResponse {
            id: "msg_01".into(),
            content: vec![NativeContentBlock::Text { text: "partial...".into() }],
            model: "claude-sonnet-4-5".into(),
            stop_reason: Some("max_tokens".into()),
            stop_sequence: None,
            usage: NativeUsage::default(),
        };

        let result = client.response_to_generate_response(&response).unwrap();
        assert!(!result.is_finished, "max_tokens stop_reason should not mark finished");
    }

    #[test]
    fn response_to_generate_response_usage_fields_mapped() {
        let client = make_client();
        let response = NativeResponse {
            id: "msg_01".into(),
            content: vec![NativeContentBlock::Text { text: "hello".into() }],
            model: "claude-sonnet-4-5".into(),
            stop_reason: Some("end_turn".into()),
            stop_sequence: None,
            usage: NativeUsage {
                input_tokens: 100,
                output_tokens: 20,
                cache_creation_input_tokens: 3,
                cache_read_input_tokens: 5,
            },
        };

        let result = client.response_to_generate_response(&response).unwrap();
        let usage = result.usage.expect("usage must be Some");
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cache_creation_tokens, 3);
        assert_eq!(usage.cache_read_tokens, 5);
        assert_eq!(usage.total(), 28);
    }

    #[test]
    fn response_to_generate_response_end_turn_is_finished() {
        let client = make_client();
        let response = NativeResponse {
            id: "msg_01".into(),
            content: vec![NativeContentBlock::Text { text: "done".into() }],
            model: "claude-sonnet-4-5".into(),
            stop_reason: Some("end_turn".into()),
            stop_sequence: None,
            usage: NativeUsage::default(),
        };

        let result = client.response_to_generate_response(&response).unwrap();
        assert!(result.is_finished);
    }

    #[test]
    fn response_to_generate_response_stop_sequence_is_finished() {
        let client = make_client();
        let response = NativeResponse {
            id: "msg_01".into(),
            content: vec![NativeContentBlock::Text { text: "done".into() }],
            model: "claude-sonnet-4-5".into(),
            stop_reason: Some("stop_sequence".into()),
            stop_sequence: None,
            usage: NativeUsage::default(),
        };

        let result = client.response_to_generate_response(&response).unwrap();
        assert!(result.is_finished);
    }

    // ========================================================================
    // SSE tests
    // ========================================================================

    #[tokio::test]
    async fn aggregate_sse_stream_collects_text_and_tool_call() {
        let sse = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"reason\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"search\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"q\\\":\\\"rust\\\"}\"}}\n\n\
event: content_block_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, mut rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let out = AnthropicNativeClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect("aggregate ok");

        assert_eq!(out.text, "hi");
        assert_eq!(out.reasoning_content.as_deref(), Some("reason"));
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].name, "search");
        assert_eq!(out.tool_calls[0].id.as_deref(), Some("t1"));
        assert_eq!(out.tool_calls[0].arguments, serde_json::json!({ "q": "rust" }));

        let mut deltas = Vec::new();
        while let Ok(d) = rx.try_recv() {
            deltas.push(d);
        }
        assert_eq!(
            deltas,
            vec![
                crate::StreamDelta::Reasoning("reason".into()),
                crate::StreamDelta::Text("hi".into()),
                crate::StreamDelta::Activity,
            ]
        );
    }

    #[test]
    fn refusal_json_preserves_usage_and_is_not_retryable() {
        let client = make_client();
        let response: NativeResponse = serde_json::from_value(serde_json::json!({
            "id": "msg_refused", "model": "m", "stop_reason": "refusal",
            "content": [], "usage": {"input_tokens": 55, "output_tokens": 0,
                "cache_read_input_tokens": 400701}
        }))
        .unwrap();
        let err = client.response_to_generate_response(&response).unwrap_err();
        assert!(!crate::is_transient(&err));
        assert!(!crate::should_fall_back(&err));
        assert!(!crate::is_context_overflow(&err));
        match err {
            DriftProviderError::ProviderRefusal { usage: Some(usage), model: Some(_) } => {
                assert_eq!(usage.input_tokens, 55);
                assert_eq!(usage.output_tokens, 0);
                assert_eq!(usage.cache_read_tokens, 400701);
            }
            other => panic!("expected provider refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn refusal_sse_preserves_usage_even_after_partial_text() {
        for partial in [false, true] {
            let mut sse = String::from(
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":55,\"output_tokens\":0,\"cache_read_input_tokens\":400701}}}\n\n",
            );
            if partial {
                sse.push_str("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n");
            }
            sse.push_str("event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"refusal\"},\"usage\":{\"output_tokens\":0}}\n\nevent: message_stop\ndata: {}\n\n");
            let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(sse))]);
            let (sink, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let err = AnthropicNativeClient::aggregate_sse_stream(Box::pin(stream), &sink)
                .await
                .unwrap_err();
            assert!(
                matches!(err, DriftProviderError::ProviderRefusal { usage: Some(ref u), .. } if u.input_tokens == 55 && u.output_tokens == 0 && u.cache_read_tokens == 400701)
            );
            if partial {
                assert_eq!(rx.try_recv().unwrap(), crate::StreamDelta::Text("partial".into()));
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[tokio::test]
    async fn aggregate_sse_stream_max_tokens_with_no_text_returns_err() {
        let sse = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"output_tokens\":1}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"let me think\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":4096}}\n\n\
event: message_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let err = AnthropicNativeClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect_err("max_tokens with no visible output must yield Err");
        let msg = err.to_string();
        assert!(
            matches!(err, DriftProviderError::MaxTokensNoOutput { usage: Some(ref u), .. } if u.output_tokens == 4096),
            "expected MaxTokensNoOutput, got: {msg}"
        );
        assert!(msg.contains("max_tokens"), "error must name the cause, got: {msg}");
    }

    #[tokio::test]
    async fn aggregate_sse_stream_captures_usage() {
        let sse = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_creation_input_tokens\":7,\"cache_read_input_tokens\":3,\"output_tokens\":1}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":12}}\n\n\
event: message_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let out = AnthropicNativeClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect("aggregate ok");

        let usage = out.usage.expect("streaming usage should be captured");
        assert_eq!(usage.input_tokens, 50);
        assert_eq!(usage.cache_creation_tokens, 7);
        assert_eq!(usage.cache_read_tokens, 3);
        assert_eq!(usage.output_tokens, 12);
        assert_eq!(usage.total(), 3 + 7 + 12);
    }

    #[tokio::test]
    async fn aggregate_sse_stream_message_delta_input_and_cache_are_optional() {
        // The real Anthropic API never sends input/cache fields in
        // message_delta (only output_tokens) — the merge logic must leave
        // message_start's values untouched when they're absent here.
        let sse = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_creation_input_tokens\":7,\"cache_read_input_tokens\":3,\"output_tokens\":1}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":12}}\n\n\
event: message_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let out = AnthropicNativeClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect("aggregate ok");

        let usage = out.usage.expect("streaming usage should be captured");
        assert_eq!(usage.input_tokens, 50, "message_start input_tokens preserved");
        assert_eq!(usage.cache_creation_tokens, 7, "message_start cache_creation preserved");
        assert_eq!(usage.cache_read_tokens, 3, "message_start cache_read preserved");
        assert_eq!(usage.output_tokens, 12, "message_delta output_tokens still overrides");
    }

    #[test]
    fn parse_next_sse_event_single() {
        let sse_data = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello\"}}\n\n";
        let mut buffer = sse_data.to_vec();

        let result = parse_next_sse_event(&mut buffer);
        assert!(result.is_some());
        let (event, data) = result.unwrap();
        assert_eq!(event, "content_block_delta");
        assert!(data.contains("\"text\":\"Hello\""));
        assert!(buffer.is_empty());
    }

    #[test]
    fn parse_next_sse_event_incomplete() {
        let sse_data = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\"";
        let mut buffer = sse_data.to_vec();

        let result = parse_next_sse_event(&mut buffer);
        assert!(result.is_none());
        assert_eq!(buffer.len(), sse_data.len());
    }

    #[test]
    fn parse_next_sse_event_skips_keepalive_before_real_event() {
        let sse = b": ping\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n";
        let mut buffer = sse.to_vec();

        let result = parse_next_sse_event(&mut buffer);
        assert!(result.is_some(), "real event behind a keep-alive must still be parsed");
        let (event, data) = result.unwrap();
        assert_eq!(event, "content_block_delta");
        assert!(data.contains("\"text\":\"Hi\""));
    }

    #[test]
    fn classify_sse_delta_distinguishes_all_kinds() {
        let text = r#"{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hi"}}"#;
        assert_eq!(
            classify_sse_delta("content_block_delta", text),
            Some(SseDelta::Text("Hi".into()))
        );

        let think =
            r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"hmm"}}"#;
        assert_eq!(
            classify_sse_delta("content_block_delta", think),
            Some(SseDelta::Reasoning("hmm".into()))
        );

        let start = r#"{"type":"content_block_start","content_block":{"type":"tool_use","id":"t1","name":"search"}}"#;
        assert_eq!(
            classify_sse_delta("content_block_start", start),
            Some(SseDelta::ToolUseStart { id: "t1".into(), name: "search".into() })
        );

        let input = r#"{"type":"content_block_delta","delta":{"type":"input_json_delta","partial_json":"{\"q\":"}}"#;
        assert_eq!(
            classify_sse_delta("content_block_delta", input),
            Some(SseDelta::ToolInputJson("{\"q\":".into()))
        );

        assert_eq!(classify_sse_delta("content_block_stop", "{}"), Some(SseDelta::BlockStop));
        assert_eq!(classify_sse_delta("message_stop", "{}"), None);
    }

    #[test]
    fn handle_sse_event_content_block_delta() {
        let data = "{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello World\"}}";
        let result = handle_sse_event("content_block_delta", data);
        assert_eq!(result, Some("Hello World".to_string()));
    }

    #[test]
    fn handle_sse_event_empty_text() {
        let data =
            "{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"\"}}";
        let result = handle_sse_event("content_block_delta", data);
        assert_eq!(result, None);
    }

    #[test]
    fn handle_sse_event_ignores_other_events() {
        let events = [
            "message_start",
            "content_block_start",
            "content_block_stop",
            "message_delta",
            "message_stop",
            "ping",
            "unknown_event",
        ];
        for event in events.iter() {
            let result = handle_sse_event(event, "{}");
            assert_eq!(result, None);
        }
    }

    // ========================================================================
    // HTTP helper tests
    // ========================================================================

    #[test]
    fn build_http_client_without_proxy() {
        let client = make_client();
        let result = client.build_http_client();
        assert!(result.is_ok(), "client without proxy should build: {:?}", result.err());
    }

    #[test]
    fn build_http_client_with_http_proxy() {
        let client = make_client().with_http_proxy("http://127.0.0.1:7890".into());
        let result = client.build_http_client();
        assert!(result.is_ok(), "client with proxy should build: {:?}", result.err());
    }

    #[test]
    fn messages_url_includes_beta_true() {
        let client = make_client();
        let url = client.messages_url();
        assert!(url.contains("?beta=true"));
        assert!(url.contains("/messages"));
    }

    #[test]
    fn messages_url_handles_trailing_slash() {
        let client = AnthropicNativeClient::new(
            "https://api.anthropic.com/".into(),
            "oat-token".into(),
            "claude-sonnet-4-5".into(),
        );
        let url = client.messages_url();
        assert_eq!(url, "https://api.anthropic.com/messages?beta=true");
        assert!(!url.contains("//messages"), "no double slash, got: {url}");
    }

    #[test]
    fn sse_parser_state_default() {
        let state = SseParserState::default();
        assert!(state.buffer.is_empty());
    }

    #[tokio::test]
    async fn aggregate_sse_stream_error_event_returns_err() {
        let sse = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n\
event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let err = AnthropicNativeClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect_err("in-stream error event must yield Err");
        let msg = err.to_string();
        assert!(
            msg.contains("overloaded_error"),
            "error must carry the original payload, got: {msg}"
        );
    }

    #[tokio::test]
    async fn aggregate_sse_stream_end_turn_stop_reason_is_ok() {
        let sse = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\n\
event: message_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let out = AnthropicNativeClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect("end_turn must remain Ok");
        assert_eq!(out.text, "done");
    }

    #[tokio::test]
    async fn aggregate_sse_stream_max_tokens_with_partial_text_keeps_output() {
        let sse = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial answer\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":4096}}\n\n\
event: message_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let out = AnthropicNativeClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect("truncated response with text must stay Ok");
        assert_eq!(out.text, "partial answer");
        assert!(out.truncated);
    }

    #[test]
    fn parse_next_sse_event_partial_then_complete() {
        let partial = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n";
        let mut buffer = partial.to_vec();

        let result = parse_next_sse_event(&mut buffer);
        assert!(result.is_none());

        buffer.extend_from_slice(b"\n");

        let result = parse_next_sse_event(&mut buffer);
        assert!(result.is_some());
        let (event, data) = result.unwrap();
        assert_eq!(event, "content_block_delta");
        assert!(data.contains("\"text\":\"Hi\""));
    }

    #[test]
    fn parse_next_sse_event_multiple_events() {
        let sse_data = b"event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"World\"}}\n\n";
        let mut buffer = sse_data.to_vec();

        let (event1, data1) = parse_next_sse_event(&mut buffer).expect("first event");
        assert_eq!(event1, "message_start");
        assert!(data1.contains("message_start"));

        let (event2, data2) = parse_next_sse_event(&mut buffer).expect("second event");
        assert_eq!(event2, "content_block_delta");
        assert!(data2.contains("\"text\":\"World\""));
        assert!(buffer.is_empty());
    }
}
