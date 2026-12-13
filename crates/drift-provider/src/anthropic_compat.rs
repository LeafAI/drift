//! Relaxed Anthropic Messages API client for providers (MiniMax, etc.) that
//! don't return all fields that aisdk's strict Anthropic parser expects.
//!
//! Uses reqwest directly with `#[serde(default)]` on all optional response fields.

use super::anthropic_native::{CacheControl, SystemBlock};
use crate::{DriftProviderError, DriftProviderResult, GenerateResponse, ToolCall};
use aisdk::core::messages::Messages;
use aisdk::core::tools::ToolList;
use futures::Stream;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::pin::Pin;

/// Default `max_tokens` for the compat path, used only when the caller passes
/// `None` (i.e. neither an explicit `max_tokens` nor a `context_window` to
/// derive one from is configured — see
/// [`DriftProviderConfig::effective_max_tokens`](crate::DriftProviderConfig::effective_max_tokens)).
/// Thinking-heavy models (e.g. kimi) spend this same budget on reasoning
/// before any visible text, so the Anthropic-style 4096 default is routinely
/// exhausted by thinking alone. 16384 leaves headroom for a long thinking
/// phase plus a substantive reply while still bounding runaway generation;
/// callers can always override.
const DEFAULT_MAX_TOKENS: u32 = 16384;

/// Truncates a payload for log output so a dropped SSE event can't flood the
/// logs with a multi-KB data line.
fn truncate_for_log(data: &str, max: usize) -> &str {
    if data.len() <= max { data } else { &data[..data.floor_char_boundary(max)] }
}

/// Sets `cache_control` on a single `AnthropicCompatRequestBlock`.
fn set_cache_control(block: &mut AnthropicCompatRequestBlock, cc: &CacheControl) {
    match block {
        AnthropicCompatRequestBlock::Text { cache_control, .. }
        | AnthropicCompatRequestBlock::Image { cache_control, .. }
        | AnthropicCompatRequestBlock::ToolUse { cache_control, .. }
        | AnthropicCompatRequestBlock::ToolResult { cache_control, .. } => {
            *cache_control = Some(cc.clone());
        }
    }
}

/// Renders an aisdk assistant content variant to a non-empty text string for
/// the relaxed (text-only) compat wire format. Tool calls and reasoning are
/// serialized into text so the assistant turn is never empty and the model
/// retains a record of the tool calls it issued.
fn render_assistant_content(
    content: &aisdk::core::language_model::LanguageModelResponseContentType,
) -> String {
    use aisdk::core::language_model::LanguageModelResponseContentType as C;
    match content {
        C::Text(t) => t.clone(),
        C::ToolCall(info) => format_tool_call(info),
        C::Reasoning { content, .. } => content.clone(),
        C::ReasonedResponse { reasoning, text, tool_calls, .. } => {
            let mut parts: Vec<String> = Vec::new();
            if !reasoning.is_empty() {
                parts.push(reasoning.clone());
            }
            if !text.is_empty() {
                parts.push(text.clone());
            }
            for tc in tool_calls {
                parts.push(format_tool_call(tc));
            }
            parts.join("\n")
        }
        C::NotSupported(_) => String::new(),
    }
}

fn format_tool_call(info: &aisdk::core::tools::ToolCallInfo) -> String {
    format!("[Tool call: {} with input {}]", info.tool.name, info.input)
}

/// Renders an aisdk assistant content variant to native Anthropic request
/// blocks. Text (and reasoning, kept as text — see below) become `text`
/// blocks; tool calls become `tool_use` blocks with their original ids.
///
/// Reasoning is deliberately NOT emitted as a `thinking` block: Anthropic
/// requires a cryptographic `signature` to replay thinking, which only the
/// originating response carries, and compatible endpoints (kimi, MiniMax)
/// reject or ignore unsigned thinking blocks. Rendering it as plain text
/// preserves the model's reasoning in context with the broadest endpoint
/// compatibility — the same choice the flattened wire format makes.
///
/// `synth_counter`/`synthesized_ids` handle tool calls that arrive with an
/// empty id (a degenerate upstream state): a placeholder id is minted and
/// queued so the following tool_result can reference the same id.
fn assistant_content_blocks(
    content: &aisdk::core::language_model::LanguageModelResponseContentType,
    synth_counter: &mut usize,
    synthesized_ids: &mut std::collections::VecDeque<String>,
) -> Vec<AnthropicCompatRequestBlock> {
    use aisdk::core::language_model::LanguageModelResponseContentType as C;

    let text_block = |text: &str| {
        (!text.is_empty()).then(|| AnthropicCompatRequestBlock::Text {
            text: text.to_string(),
            cache_control: None,
        })
    };
    let tool_use_block =
        |info: &aisdk::core::tools::ToolCallInfo,
         synth_counter: &mut usize,
         synthesized_ids: &mut std::collections::VecDeque<String>| {
            let id = if info.tool.id.is_empty() {
                *synth_counter += 1;
                let id = format!("toolu_drift_{synth_counter}");
                synthesized_ids.push_back(id.clone());
                id
            } else {
                info.tool.id.clone()
            };
            AnthropicCompatRequestBlock::ToolUse {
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
            let mut blocks: Vec<AnthropicCompatRequestBlock> =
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
/// (merging consecutive same-role turns into one multi-block message — the
/// canonical Anthropic shape for "assistant text + several tool_use calls" and
/// "one user turn carrying several tool_result blocks"); otherwise pushes a
/// new message.
fn push_or_merge_blocks(
    messages: &mut Vec<AnthropicCompatMessage>,
    role: &str,
    blocks: Vec<AnthropicCompatRequestBlock>,
) {
    if let Some(last) = messages.last_mut()
        && last.role == role
        && let AnthropicCompatMessageContent::Blocks(existing) = &mut last.content
    {
        existing.extend(blocks);
        return;
    }
    messages.push(AnthropicCompatMessage {
        role: role.to_string(),
        content: AnthropicCompatMessageContent::Blocks(blocks),
    });
}

/// Relaxed Anthropic-compatible client.
#[derive(Debug, Clone)]
pub(crate) struct AnthropicCompatClient {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub(crate) thinking_profile: Option<crate::thinking::ThinkingProfile>,
    pub(crate) default_reasoning_effort: Option<String>,
    /// When true, tool calls / tool results are flattened into plain text (the
    /// legacy wire format for endpoints that reject native content blocks).
    /// Default false: assistant tool calls serialize as `tool_use` blocks and
    /// tool results as `tool_result` blocks, so the model sees a native agent
    /// trajectory instead of a textual description of one.
    pub flatten_tool_messages: bool,
    /// Optional HTTP proxy URL for reqwest.
    pub http_proxy: Option<String>,
    /// Optional HTTPS proxy URL for reqwest.
    pub https_proxy: Option<String>,
    /// Authentication type: "api-key" (default) sends `x-api-key` header,
    /// "bearer" sends `Authorization: Bearer <token>` (for OAuth tokens).
    pub auth_type: Option<String>,
    /// Extra HTTP headers merged into every request.
    pub custom_headers: std::collections::HashMap<String, String>,
    /// Tool documentation injected as a separate cached system block.
    pub tool_documentation: Option<String>,
}

impl AnthropicCompatClient {
    pub fn new(base_url: String, api_key: String, model: String) -> Self {
        Self {
            base_url,
            api_key,
            model,
            thinking_profile: None,
            default_reasoning_effort: None,
            flatten_tool_messages: false,
            http_proxy: None,
            https_proxy: None,
            auth_type: None,
            custom_headers: std::collections::HashMap::new(),
            tool_documentation: None,
        }
    }

    fn cc_1h() -> CacheControl {
        CacheControl { cc_type: "ephemeral".into(), ttl: Some("1h".into()), scope: None }
    }

    pub fn with_flatten_tool_messages(mut self, flatten: bool) -> Self {
        self.flatten_tool_messages = flatten;
        self
    }

    pub fn with_http_proxy(mut self, url: String) -> Self {
        self.http_proxy = Some(url);
        self
    }

    pub fn with_https_proxy(mut self, url: String) -> Self {
        self.https_proxy = Some(url);
        self
    }

    pub fn with_auth_type(mut self, auth_type: String) -> Self {
        self.auth_type = Some(auth_type);
        self
    }

    pub fn with_custom_headers(
        mut self,
        headers: std::collections::HashMap<String, String>,
    ) -> Self {
        self.custom_headers = headers;
        self
    }

    /// Applies the appropriate auth headers based on `auth_type`:
    /// "bearer" → `Authorization: Bearer <token>`, else → `x-api-key`.
    /// Custom headers are merged after the auth header.
    fn add_auth_headers(&self, req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        let req = match self.auth_type.as_deref() {
            Some("bearer") => req.header("Authorization", format!("Bearer {}", self.api_key)),
            _ => req.header("x-api-key", &self.api_key),
        }
        .header("anthropic-version", "2023-06-01");
        self.custom_headers.iter().fold(req, |r, (k, v)| r.header(k, v))
    }

    /// Builds a reqwest::Client with proxy configuration from profile fields.
    fn build_http_client(&self) -> DriftProviderResult<reqwest::Client> {
        let mut builder = reqwest::Client::builder();
        if let Some(ref url) = self.http_proxy {
            tracing::info!("Using HTTP proxy: {url}");
            let proxy = reqwest::Proxy::http(url).map_err(|e| {
                DriftProviderError::InitializationError(format!("bad http_proxy URL: {e}"))
            })?;
            builder = builder.proxy(proxy);
        }
        if let Some(ref url) = self.https_proxy {
            tracing::info!("Using HTTPS proxy: {url}");
            let proxy = reqwest::Proxy::https(url).map_err(|e| {
                DriftProviderError::InitializationError(format!("bad https_proxy URL: {e}"))
            })?;
            builder = builder.proxy(proxy);
        }
        builder.build().map_err(|e| {
            DriftProviderError::InitializationError(format!("failed to build HTTP client: {e}"))
        })
    }

    pub fn name(&self) -> String {
        format!("anthropic_compatible/{}", self.model)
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
        let url = format!("{}/messages", self.base_url.trim_end_matches('/'));

        let client = self.build_http_client()?;
        let resp = crate::retry::send_with_retry(&crate::RetryConfig::default(), || {
            self.add_auth_headers(
                client.post(&url).header("content-type", "application/json").json(&request),
            )
        })
        .await
        .map_err(|e| DriftProviderError::InitializationError(format!("HTTP error: {e}")))?;

        let status = resp.status();
        let body = resp.text().await.map_err(|e| {
            DriftProviderError::InitializationError(format!("Failed to read response: {e}"))
        })?;

        if !status.is_success() {
            // Structured error so callers can branch on the HTTP status (e.g.
            // 429 rate limiting) instead of parsing the formatted message.
            return Err(DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
                details: format!("API error: {status} - {body}"),
                status_code: Some(status),
            }));
        }

        let response: AnthropicCompatResponse = serde_json::from_str(&body).map_err(|e| {
            DriftProviderError::InitializationError(format!("Failed to parse response: {e}"))
        })?;

        self.response_to_generate_response(&response)
    }

    pub async fn stream_text(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> DriftProviderResult<Pin<Box<dyn Stream<Item = Result<String, DriftProviderError>> + Send>>>
    {
        let request = self.build_request(messages, tools, true, max_tokens, temperature);
        let url = format!("{}/messages", self.base_url.trim_end_matches('/'));

        let client = self.build_http_client()?;
        let resp = crate::retry::send_with_retry(&crate::RetryConfig::default(), || {
            self.add_auth_headers(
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
            return Err(DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
                details: format!("API error: {status} - {body}"),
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
                // Always yield `Some(Vec<_>)` so the stream is never terminated
                // early: a chunk that does not complete an SSE event yields an
                // empty Vec (consumed downstream), not end-of-stream. All events
                // parsed from a single chunk are emitted, not just the first.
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

    /// Aggregates an Anthropic SSE byte stream into a GenerateResponse while
    /// forwarding text/reasoning deltas to `sink`. Tool-use blocks are
    /// assembled from content_block_start (id/name) + input_json_delta
    /// (concatenated partial JSON) + content_block_stop.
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
        // Currently-open tool_use block: (id, name, accumulated partial JSON).
        let mut open_tool: Option<(String, String, String)> = None;
        let mut usage: Option<crate::TokenUsage> = None;
        // Stop reason from the final message_delta (e.g. "end_turn",
        // "max_tokens"). Drives the empty-output check after the loop.
        let mut stop_reason: Option<String> = None;

        tracing::debug!("aggregate_sse_stream: stream started");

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
                                // Anthropic-compatible endpoints (verified against
                                // kimi) report the authoritative cache/input counts
                                // here rather than in message_start, where they are
                                // still zeroed at turn start. Only override when the
                                // field is actually present so the real Anthropic
                                // API (which omits these here) is unaffected.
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
                    // An in-stream error (e.g. overloaded_error) means the
                    // response is unusable: surface it instead of silently
                    // aggregating into an empty Ok response.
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

        // Thinking-heavy models (e.g. kimi) spend the max_tokens budget on
        // reasoning first; when it runs out mid-thinking the stream ends with
        // stop_reason=max_tokens and zero text deltas. Returning Ok with empty
        // text would surface to the user as a silent stop, so report it as an
        // error instead. Truncation WITH visible text (or tool calls) is
        // legitimate: keep the partial output and just warn.
        if stop_reason.as_deref() == Some("max_tokens") {
            if text.trim().is_empty() && tool_calls.is_empty() {
                tracing::warn!(
                    output_tokens = usage.as_ref().map(|u| u.output_tokens).unwrap_or(0),
                    reasoning_chars = reasoning.len(),
                    "provider exhausted max_tokens during thinking with no visible output"
                );
                return Err(DriftProviderError::MaxTokensNoOutput(format!(
                    "the model exhausted its max_tokens budget before producing any visible \
                     output ({} reasoning characters were generated). Increase max_tokens or \
                     retry with a narrower prompt.",
                    reasoning.len()
                )));
            }
            tracing::warn!(
                text_chars = text.len(),
                tool_calls = tool_calls.len(),
                "response truncated at max_tokens; keeping partial output"
            );
        }

        Ok(GenerateResponse {
            provider_replay: None,
            text,
            tool_calls,
            tool_results: Vec::new(), // compat client does not execute tools
            is_finished: true,
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
            usage,
            model_used: None,
        })
    }

    /// Streaming counterpart of `generate_text`. Forwards text + thinking
    /// deltas to `sink` and returns the aggregated response (including any
    /// tool_use calls the model emitted).
    pub(crate) async fn generate_text_with_tools_streaming(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
        sink: tokio::sync::mpsc::UnboundedSender<crate::StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        let request = self.build_request(messages, tools, true, max_tokens, temperature);
        let url = format!("{}/messages", self.base_url.trim_end_matches('/'));

        let client = self.build_http_client()?;
        let resp = crate::retry::send_with_retry(&crate::RetryConfig::default(), || {
            self.add_auth_headers(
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
            return Err(DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
                details: format!("API error: {status} - {body}"),
                status_code: Some(status),
            }));
        }

        let byte_stream = resp.bytes_stream().map(|r| {
            r.map_err(|e| DriftProviderError::InitializationError(format!("Stream error: {e}")))
        });
        Self::aggregate_sse_stream(Box::pin(byte_stream), &sink)
            .await
            .map_err(|e| e.with_refusal_model(&self.model))
    }

    fn build_request(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        stream: bool,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> AnthropicCompatRequest {
        let mut system: Option<Vec<SystemBlock>> = None;
        let mut anthropic_messages: Vec<AnthropicCompatMessage> = Vec::new();
        let flatten = self.flatten_tool_messages;
        // FIFO of ids synthesized for tool_use blocks that arrived without one,
        // so the matching tool_result can reuse the same id (Anthropic requires
        // tool_result.tool_use_id to reference a prior tool_use id).
        let mut synthesized_ids: std::collections::VecDeque<String> =
            std::collections::VecDeque::new();
        let mut synth_counter: usize = 0;

        for msg in messages {
            match msg {
                aisdk::core::messages::Message::System(s) => {
                    let mut blocks = Vec::new();
                    // Compat endpoints (kimi, MiniMax) are not Anthropic first-party:
                    // no billing header and no OAuth identity block, both of which
                    // are Anthropic-internal. Main instructions are cached with a
                    // plain ephemeral marker — `scope:"global"` is an Anthropic
                    // extension that compat endpoints either ignore or, worse,
                    // fold into the cache key so it never matches (verified against
                    // the kimi endpoint).
                    blocks.push(SystemBlock {
                        block_type: "text".to_string(),
                        text: s.content.clone(),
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
                aisdk::core::messages::Message::User(u) => {
                    if flatten {
                        // Flattened (legacy plain-text) endpoints have no
                        // content-block contract to embed an image into --
                        // media is silently dropped on this path, matching
                        // `flatten`'s existing text-only nature.
                        anthropic_messages.push(AnthropicCompatMessage {
                            role: "user".to_string(),
                            content: AnthropicCompatMessageContent::Text(u.content.clone()),
                        });
                    } else {
                        let mut blocks: Vec<AnthropicCompatRequestBlock> = u
                            .media
                            .iter()
                            .filter(|m| m.is_image())
                            .map(|m| AnthropicCompatRequestBlock::Image {
                                source: AnthropicCompatImageSource::base64(
                                    m.mime_type.clone(),
                                    m.data.clone(),
                                ),
                                cache_control: None,
                            })
                            .collect();
                        if !u.content.is_empty() {
                            blocks.push(AnthropicCompatRequestBlock::Text {
                                text: u.content.clone(),
                                cache_control: None,
                            });
                        }
                        if !blocks.is_empty() {
                            push_or_merge_blocks(&mut anthropic_messages, "user", blocks);
                        }
                    }
                }
                aisdk::core::messages::Message::Assistant(a) => {
                    if flatten {
                        // Render every assistant content variant to text. A tool-call
                        // or reasoning turn must NOT collapse to an empty string: the
                        // Anthropic-compatible API rejects messages with empty
                        // `content`, and an empty turn also erases the model's record
                        // of the tool call it just made (so it can't reason over the
                        // matching "Tool result for …" user message that follows).
                        let content = render_assistant_content(&a.content);
                        if !content.is_empty() {
                            anthropic_messages.push(AnthropicCompatMessage {
                                role: "assistant".to_string(),
                                content: AnthropicCompatMessageContent::Text(content),
                            });
                        }
                    } else {
                        // Native blocks: tool calls become tool_use blocks so the
                        // model sees its own agent trajectory (matching the
                        // tool_result blocks that follow) instead of a textual
                        // description of it. A fully-empty turn is still skipped.
                        let blocks = assistant_content_blocks(
                            &a.content,
                            &mut synth_counter,
                            &mut synthesized_ids,
                        );
                        if !blocks.is_empty() {
                            push_or_merge_blocks(&mut anthropic_messages, "assistant", blocks);
                        }
                    }
                }
                aisdk::core::messages::Message::Tool(t) => {
                    if flatten {
                        anthropic_messages.push(AnthropicCompatMessage {
                            role: "user".to_string(),
                            content: AnthropicCompatMessageContent::Text(format!(
                                "Tool result for {}: {}",
                                t.tool.name,
                                match &t.output {
                                    Ok(v) => serde_json::to_string(v).unwrap_or_default(),
                                    Err(e) => format!("Error: {e}"),
                                }
                            )),
                        });
                    } else {
                        let tool_use_id = if t.tool.id.is_empty() {
                            synthesized_ids
                                .pop_front()
                                .unwrap_or_else(|| "toolu_unknown".to_string())
                        } else {
                            t.tool.id.clone()
                        };
                        let (text, is_error) = match &t.output {
                            Ok(v) => (serde_json::to_string(v).unwrap_or_default(), false),
                            Err(e) => (format!("Error: {e}"), true),
                        };
                        let image_blocks: Vec<AnthropicCompatToolResultBlock> = t
                            .media
                            .iter()
                            .filter(|m| m.is_image())
                            .map(|m| AnthropicCompatToolResultBlock::Image {
                                source: AnthropicCompatImageSource::base64(
                                    m.mime_type.clone(),
                                    m.data.clone(),
                                ),
                            })
                            .collect();
                        let content = if image_blocks.is_empty() {
                            AnthropicCompatToolResultContent::Text(text)
                        } else {
                            let mut blocks = vec![AnthropicCompatToolResultBlock::Text { text }];
                            blocks.extend(image_blocks);
                            AnthropicCompatToolResultContent::Blocks(blocks)
                        };
                        push_or_merge_blocks(
                            &mut anthropic_messages,
                            "user",
                            vec![AnthropicCompatRequestBlock::ToolResult {
                                tool_use_id,
                                content,
                                is_error,
                                cache_control: None,
                            }],
                        );
                    }
                }
                aisdk::core::messages::Message::Developer(d) => {
                    if system.is_none() {
                        let mut blocks = Vec::new();
                        // See the System branch: no Anthropic-internal billing
                        // header or identity block on compat endpoints.
                        blocks.push(SystemBlock {
                            block_type: "text".to_string(),
                            text: d.clone(),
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

        // At most 4 blocks with cache_control total (system + messages). Only
        // apply message-level cache_control when there are system blocks present;
        // without system context the benefit is negligible and the markers add
        // noise. Each slot marks ONE breakpoint (the prefix ending at that block),
        // so we mark only the LAST block of a target message — see the native
        // provider for the same rule.
        if system.is_some() {
            const MAX_CACHE_BLOCKS: usize = 4;
            let system_cache_count = system
                .as_ref()
                .map(|blocks| blocks.iter().filter(|b| b.cache_control.is_some()).count())
                .unwrap_or(0);
            let message_slots = MAX_CACHE_BLOCKS.saturating_sub(system_cache_count);

            let last_user_idx = anthropic_messages.iter().rposition(|m| m.role == "user");
            if message_slots > 0
                && let Some(last_assistant) =
                    anthropic_messages.iter_mut().rev().find(|m| m.role == "assistant")
                && let AnthropicCompatMessageContent::Blocks(blocks) = &mut last_assistant.content
                && let Some(last) = blocks.last_mut()
            {
                set_cache_control(last, &Self::cc_1h());
            }
            if message_slots > 1
                && let Some(last_user) = last_user_idx
                    .and_then(|idx| idx.checked_sub(1))
                    .and_then(|i| anthropic_messages.get_mut(i))
                    .filter(|m| m.role == "user")
                && let AnthropicCompatMessageContent::Blocks(blocks) = &mut last_user.content
                && let Some(last) = blocks.last_mut()
            {
                set_cache_control(last, &Self::cc_1h());
            }
        }

        let anthropic_tools: Option<Vec<AnthropicCompatTool>> = tools.map(|tool_list| {
            let guard = tool_list.tools.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .iter()
                .map(|t| AnthropicCompatTool {
                    name: t.name.clone(),
                    description: t.description.clone(),
                    input_schema: t.input_schema.clone(),
                })
                .collect()
        });

        AnthropicCompatRequest {
            model: self.model.clone(),
            max_tokens: max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            messages: anthropic_messages,
            system,
            stream: Some(stream),
            tools: anthropic_tools,
            thinking_fields: self
                .thinking_profile
                .map(|p| {
                    p.request_fields(
                        self.default_reasoning_effort.as_deref(),
                        Some(max_tokens.unwrap_or(DEFAULT_MAX_TOKENS)),
                    )
                })
                .unwrap_or_default(),
            temperature,
            top_p: None,
            top_k: None,
        }
    }

    fn response_to_generate_response(
        &self,
        response: &AnthropicCompatResponse,
    ) -> DriftProviderResult<GenerateResponse> {
        let mut text = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();

        for block in &response.content {
            match block {
                AnthropicCompatContentBlock::Text { text: t } => {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str(t);
                }
                AnthropicCompatContentBlock::ToolUse { id, name, input } => {
                    tool_calls.push(ToolCall {
                        name: name.clone(),
                        arguments: input.clone(),
                        id: Some(id.clone()),
                    });
                }
                _ => {}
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

        Ok(GenerateResponse {
            text,
            tool_calls,
            is_finished: response
                .stop_reason
                .as_deref()
                .is_some_and(|r| r == "end_turn" || r == "stop_sequence"),
            usage,
            ..Default::default()
        })
    }
}

// ---------------------------------------------------------------------------
// SSE Streaming Support
// ---------------------------------------------------------------------------

#[derive(Default)]
struct SseParserState {
    buffer: Vec<u8>,
}

#[derive(Debug, Deserialize)]
struct SseContentBlockDelta {
    #[serde(default)]
    delta: SseTextDelta,
}

#[derive(Debug, Default, Deserialize)]
struct SseTextDelta {
    #[serde(default)]
    text: String,
}

#[derive(Debug, Default, Deserialize)]
struct SseMessageStart {
    message: SseMessageStartInner,
}
#[derive(Debug, Default, Deserialize)]
struct SseMessageStartInner {
    #[serde(default)]
    usage: Option<AnthropicCompatUsage>,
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
/// and never revised). Anthropic-*compatible* endpoints (verified against
/// kimi) instead send the message_start snapshot with `cache_read_input_tokens`
/// / `cache_creation_input_tokens` still zeroed — the real, authoritative
/// cache counts only show up once the turn completes, in this event. All
/// fields are therefore optional and merged into the running usage rather
/// than assumed absent, so the compat path doesn't silently drop them.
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

fn parse_next_sse_event(buffer: &mut Vec<u8>) -> Option<(String, String)> {
    loop {
        // Locate the next block terminator: a blank line, i.e. `\n\n` for LF
        // streams or `\r\n\r\n` for CRLF streams (matched here as `\n\r\n`,
        // the tail of the first line's `\r\n` followed by the empty line).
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
        // No complete block yet: need more bytes from the stream.
        let block_end = block_end?;

        let mut event_name = String::new();
        let mut data = String::new();
        let mut event_found = false;
        let mut data_found = false;
        {
            let event_str = String::from_utf8_lossy(&buffer[..block_end]);
            for line in event_str.split('\n') {
                // Per the SSE spec the space after the field colon is
                // optional (`event:foo` is as valid as `event: foo`), and
                // CRLF lines carry a trailing `\r`; trim handles both.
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
        // A complete block that wasn't a full event (e.g. a `data:`-only
        // keep-alive or `: comment`): skip it and keep scanning the remaining
        // buffer rather than returning None, which would stop the caller's
        // `while let` loop and drop any complete events still buffered behind it.
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SseDelta {
    Text(String),
    Reasoning(String),
    ToolUseStart { id: String, name: String },
    ToolInputJson(String),
    BlockStop,
}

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

/// Classifies one Anthropic streaming SSE event into a typed delta. Returns
/// `None` for events we ignore (message_start/stop, ping, empty deltas).
/// Dropped events are logged at debug level (data truncated) so silent
/// discard paths are observable without flooding the logs.
pub(crate) fn classify_sse_delta(event: &str, data: &str) -> Option<SseDelta> {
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
                    // Includes signature_delta and any future delta kinds.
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

fn handle_sse_event(event: &str, data: &str) -> Option<String> {
    match event {
        "content_block_delta" => {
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

// ---------------------------------------------------------------------------
// Relaxed request types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize)]
struct AnthropicCompatRequest {
    pub model: String,
    pub max_tokens: u32,
    pub messages: Vec<AnthropicCompatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<Vec<SystemBlock>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<AnthropicCompatTool>>,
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
struct AnthropicCompatMessage {
    pub role: String,
    pub content: AnthropicCompatMessageContent,
}

/// Message content on the wire: either a plain string (flattened format and
/// system-style turns) or a list of native Anthropic content blocks.
#[derive(Debug, Serialize)]
#[serde(untagged)]
enum AnthropicCompatMessageContent {
    Text(String),
    Blocks(Vec<AnthropicCompatRequestBlock>),
}

/// Native Anthropic request content block. Only the variants drift emits are
/// modeled: `text` and `tool_use` on assistant turns, `image` on user turns
/// (media attachments) and inside `tool_result` (vision-capable tool
/// results), `tool_result` on user turns.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type")]
enum AnthropicCompatRequestBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    /// Inline base64 image content, from `UserMessage::media` or a
    /// vision-capable tool's `ToolResultInfo::media`.
    #[serde(rename = "image")]
    Image {
        source: AnthropicCompatImageSource,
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
        content: AnthropicCompatToolResultContent,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

/// A `tool_result` block's `content`: plain text (the common case) or a
/// list of text/image blocks, letting a vision-capable tool result embed an
/// image alongside its text.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(untagged)]
enum AnthropicCompatToolResultContent {
    Text(String),
    Blocks(Vec<AnthropicCompatToolResultBlock>),
}

impl From<String> for AnthropicCompatToolResultContent {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

/// A single block inside a `tool_result`'s `content` array. Narrower than
/// [`AnthropicCompatRequestBlock`] -- `tool_result.content` only accepts
/// `text`/`image`, not nested `tool_use`/`tool_result` blocks.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(tag = "type")]
enum AnthropicCompatToolResultBlock {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "image")]
    Image { source: AnthropicCompatImageSource },
}

/// A base64-encoded image source, mirroring Anthropic's `image` content
/// block shape: `{"type": "base64", "media_type": "...", "data": "..."}`.
#[derive(Debug, Clone, Serialize, PartialEq)]
struct AnthropicCompatImageSource {
    #[serde(rename = "type")]
    source_type: String,
    media_type: String,
    data: String,
}

impl AnthropicCompatImageSource {
    fn base64(media_type: impl Into<String>, data: impl Into<String>) -> Self {
        Self { source_type: "base64".to_string(), media_type: media_type.into(), data: data.into() }
    }
}

#[derive(Debug, Serialize)]
struct AnthropicCompatTool {
    pub name: String,
    pub description: String,
    pub input_schema: schemars::Schema,
}

// ---------------------------------------------------------------------------
// Relaxed response types — all optional fields have #[serde(default)]
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct AnthropicCompatResponse {
    #[serde(default)]
    pub id: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub content: Vec<AnthropicCompatContentBlock>,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub stop_reason: Option<String>,
    #[serde(default)]
    pub usage: AnthropicCompatUsage,
}

#[allow(dead_code)]
#[derive(Debug, Default, Deserialize)]
struct AnthropicCompatUsage {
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
enum AnthropicCompatContentBlock {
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

fn null_as_default<'de, D, T: Default + Deserialize<'de>>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<T>::deserialize(d).map(|o| o.unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_sse_delta_distinguishes_text_thinking_and_tool_use() {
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

    #[tokio::test]
    async fn aggregate_sse_stream_collects_text_reasoning_and_tool_call() {
        let sse = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"reason\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
event: content_block_start\ndata: {\"type\":\"content_block_start\",\"content_block\":{\"type\":\"tool_use\",\"id\":\"t1\",\"name\":\"search\"}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"q\\\":\\\"rust\\\"}\"}}\n\n\
event: content_block_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, mut rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let out = AnthropicCompatClient::aggregate_sse_stream(Box::pin(stream), &sink)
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
    fn test_parse_next_sse_event_single_event() {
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
    fn test_parse_next_sse_event_multiple_events() {
        let sse_data = b"event: message_start\ndata: {\"type\":\"message_start\"}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"World\"}}\n\n";
        let mut buffer = sse_data.to_vec();

        let result1 = parse_next_sse_event(&mut buffer);
        assert!(result1.is_some());
        let (event1, data1) = result1.unwrap();
        assert_eq!(event1, "message_start");
        assert!(data1.contains("message_start"));

        let result2 = parse_next_sse_event(&mut buffer);
        assert!(result2.is_some());
        let (event2, data2) = result2.unwrap();
        assert_eq!(event2, "content_block_delta");
        assert!(data2.contains("\"text\":\"World\""));
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_parse_next_sse_event_incomplete_event() {
        let sse_data = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\"";
        let mut buffer = sse_data.to_vec();

        let result = parse_next_sse_event(&mut buffer);
        assert!(result.is_none());
        assert_eq!(buffer.len(), sse_data.len());
    }

    #[test]
    fn test_parse_next_sse_event_partial_event_then_complete() {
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
    fn test_parse_next_sse_event_skips_keepalive_block_before_real_event() {
        // A `data:`-only keep-alive block (no `event:` line) followed by a real
        // event must NOT cause the parser to return None and strand the real
        // event behind it. The parser must skip the incomplete block and return
        // the following complete event in the same call.
        let sse = b": ping\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n";
        let mut buffer = sse.to_vec();

        let result = parse_next_sse_event(&mut buffer);
        assert!(result.is_some(), "real event behind a keep-alive must still be parsed");
        let (event, data) = result.unwrap();
        assert_eq!(event, "content_block_delta");
        assert!(data.contains("\"text\":\"Hi\""));
    }

    #[test]
    fn test_parse_next_sse_event_no_space_after_colon() {
        // Per the SSE spec the space after `event:`/`data:` is optional. Some
        // providers (e.g. kimi) emit `event:message_start` with no space —
        // these frames must parse instead of being silently dropped.
        let sse = b"event:content_block_delta\ndata:{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n";
        let mut buffer = sse.to_vec();

        let result = parse_next_sse_event(&mut buffer);
        assert!(result.is_some(), "no-space SSE fields must still parse");
        let (event, data) = result.unwrap();
        assert_eq!(event, "content_block_delta");
        assert!(data.contains("\"text\":\"Hi\""));
        assert!(buffer.is_empty());
    }

    #[test]
    fn test_parse_next_sse_event_crlf_line_endings() {
        // A CRLF stream terminates blocks with `\r\n\r\n`; both events must
        // parse and the buffer must drain completely.
        let sse = b"event: message_start\r\ndata: {\"type\":\"message_start\"}\r\n\r\nevent:content_block_delta\r\ndata:{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\r\n\r\n";
        let mut buffer = sse.to_vec();

        let (event1, data1) = parse_next_sse_event(&mut buffer).expect("first CRLF event");
        assert_eq!(event1, "message_start");
        assert!(data1.contains("message_start"));

        let (event2, data2) = parse_next_sse_event(&mut buffer).expect("second CRLF event");
        assert_eq!(event2, "content_block_delta");
        assert!(data2.contains("\"text\":\"Hi\""));
        assert!(buffer.is_empty());
    }

    #[test]
    fn refusal_json_preserves_usage_and_is_not_retryable() {
        let client = native_client();
        let response: AnthropicCompatResponse = serde_json::from_value(serde_json::json!({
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
            let err = AnthropicCompatClient::aggregate_sse_stream(Box::pin(stream), &sink)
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
        // Thinking-heavy models can exhaust the max_tokens budget during the
        // thinking phase: the stream then ends with stop_reason=max_tokens and
        // zero text deltas. This must surface as Err, not Ok(empty text) —
        // the user would otherwise see the turn silently end with no output.
        let sse = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":100,\"output_tokens\":1}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"let me think\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":4096}}\n\n\
event: message_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let err = AnthropicCompatClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect_err("max_tokens with no visible output must yield Err");
        let msg = err.to_string();
        assert!(
            matches!(err, DriftProviderError::MaxTokensNoOutput(_)),
            "expected MaxTokensNoOutput, got: {msg}"
        );
        assert!(msg.contains("max_tokens"), "error must name the cause, got: {msg}");
    }

    #[tokio::test]
    async fn aggregate_sse_stream_max_tokens_with_partial_text_keeps_output() {
        // stop_reason=max_tokens WITH visible text is a legitimate truncation
        // (thinking finished, the reply was cut off): keep the partial text
        // and return Ok.
        let sse = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"partial answer\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":4096}}\n\n\
event: message_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let out = AnthropicCompatClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect("truncated response with text must stay Ok");
        assert_eq!(out.text, "partial answer");
    }

    #[tokio::test]
    async fn aggregate_sse_stream_end_turn_stop_reason_is_ok() {
        // A normal end_turn stop reason must not trip the max_tokens guard
        // even when the text happens to be empty.
        let sse = b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"done\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\n\
event: message_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let out = AnthropicCompatClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect("end_turn must remain Ok");
        assert_eq!(out.text, "done");
    }

    #[test]
    fn build_request_uses_raised_default_max_tokens() {
        let client = AnthropicCompatClient::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "test-model".to_string(),
        );
        let messages = Messages::new();

        // No explicit max_tokens: the raised default must be serialized.
        let request = client.build_request(&messages, None, false, None, None);
        assert_eq!(request.max_tokens, DEFAULT_MAX_TOKENS);
        let json = serde_json::to_value(&request).expect("request serializes");
        assert_eq!(json["max_tokens"], serde_json::json!(DEFAULT_MAX_TOKENS));

        // An explicit max_tokens always wins over the default.
        let request = client.build_request(&messages, None, false, Some(8192), None);
        assert_eq!(request.max_tokens, 8192);
    }

    #[tokio::test]
    async fn aggregate_sse_stream_error_event_returns_err() {
        // An in-stream `event: error` (e.g. kimi's overloaded_error) must
        // surface as Err, not aggregate into an empty Ok response.
        let sse = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n\
event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let err = AnthropicCompatClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect_err("in-stream error event must yield Err");
        let msg = err.to_string();
        assert!(
            msg.contains("overloaded_error"),
            "error must carry the original payload for debugging, got: {msg}"
        );
    }

    #[test]
    fn test_handle_sse_event_content_block_delta() {
        let data = "{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello World\"}}";
        let result = handle_sse_event("content_block_delta", data);
        assert_eq!(result, Some("Hello World".to_string()));
    }

    #[test]
    fn test_handle_sse_event_empty_text() {
        let data =
            "{\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"\"}}";
        let result = handle_sse_event("content_block_delta", data);
        assert_eq!(result, None);
    }

    #[test]
    fn test_handle_sse_event_other_events() {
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

    #[test]
    fn test_handle_sse_event_invalid_json() {
        let result = handle_sse_event("content_block_delta", "invalid json");
        assert_eq!(result, None);
    }

    #[test]
    fn test_handle_sse_event_missing_delta() {
        let data = "{\"type\":\"content_block_delta\"}";
        let result = handle_sse_event("content_block_delta", data);
        assert_eq!(result, None);
    }

    #[test]
    fn test_sse_parser_state_default() {
        let state = SseParserState::default();
        assert!(state.buffer.is_empty());
    }

    #[tokio::test]
    async fn test_sse_scan_emits_all_events_and_survives_empty_chunks() {
        // Mirrors the scan/flat_map pipeline used in stream_text. Chunks are
        // crafted so that: chunk 0 carries two complete events (both must be
        // emitted, not just the first), chunk 1 carries no complete event (must
        // NOT terminate the stream), and chunk 2 completes the split event.
        let chunks: Vec<Result<Vec<u8>, DriftProviderError>> = vec![
            Ok(b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"A\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"B\"}}\n\n".to_vec()),
            Ok(b"event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"C\"}}\n".to_vec()),
            Ok(b"\n".to_vec()),
        ];

        let stream = futures::stream::iter(chunks)
            .scan(SseParserState::default(), |state, bytes| {
                let bytes = match bytes {
                    Ok(b) => b,
                    Err(e) => return futures::future::ready(Some(vec![Err(e)])),
                };
                state.buffer.extend_from_slice(&bytes);
                let mut results = Vec::new();
                while let Some((event, data)) = parse_next_sse_event(&mut state.buffer) {
                    if let Some(text) = handle_sse_event(&event, &data) {
                        results.push(Ok::<String, DriftProviderError>(text));
                    }
                }
                futures::future::ready(Some(results))
            })
            .flat_map(futures::stream::iter);

        let collected: Vec<String> = stream.map(|r| r.unwrap()).collect().await;
        assert_eq!(collected, vec!["A", "B", "C"]);
    }

    #[test]
    fn test_build_request_stream_flag() {
        let client = AnthropicCompatClient::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "test-model".to_string(),
        );

        let messages = Messages::new();
        let request = client.build_request(&messages, None, true, None, None);
        assert_eq!(request.stream, Some(true));

        let request2 = client.build_request(&messages, None, false, None, None);
        assert_eq!(request2.stream, Some(false));
    }

    #[test]
    fn test_build_request_tool_call_assistant_is_not_empty() {
        use aisdk::core::language_model::LanguageModelResponseContentType as C;
        use aisdk::core::messages::{AssistantMessage, Message};
        use aisdk::core::tools::ToolCallInfo;

        let client = AnthropicCompatClient::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "test-model".to_string(),
        );

        let mut info = ToolCallInfo::new("get_weather");
        info.id("call-1");
        info.input(serde_json::json!({"city": "SF"}));

        let messages: Messages = vec![
            Message::User(aisdk::core::messages::UserMessage::new("weather?")),
            Message::Assistant(AssistantMessage::new(C::ToolCall(info), None)),
        ];

        let request = client.build_request(&messages, None, false, None, None);

        // The assistant tool-call turn must be present with non-empty content
        // carrying the tool name — never collapsed to an empty string (which the
        // compat API rejects and which loses the model's tool-call context).
        let assistant = request
            .messages
            .iter()
            .find(|m| m.role == "assistant")
            .expect("assistant message must be present");
        let json = serde_json::to_value(&assistant.content).expect("content serializes");
        let blocks = json.as_array().expect("native assistant content is a block array");
        assert!(!blocks.is_empty(), "assistant content must not be empty");
        assert!(
            blocks.iter().any(|b| b["type"] == "tool_use" && b["name"] == "get_weather"),
            "assistant content should record the tool call, got: {json}"
        );
    }

    #[test]
    fn test_render_assistant_content_variants() {
        use aisdk::core::language_model::LanguageModelResponseContentType as C;
        use aisdk::core::tools::ToolCallInfo;

        assert_eq!(render_assistant_content(&C::Text("hi".to_string())), "hi");
        // An empty text turn renders empty and is skipped by build_request.
        assert_eq!(render_assistant_content(&C::Text(String::new())), "");

        let mut info = ToolCallInfo::new("search");
        info.input(serde_json::json!({"q": "rust"}));
        let rendered = render_assistant_content(&C::ToolCall(info));
        assert!(rendered.contains("search") && rendered.contains("rust"));
    }

    #[tokio::test]
    async fn aggregate_sse_stream_captures_usage() {
        // message_start carries input + cache fields; message_delta finalizes output.
        let sse = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":50,\"cache_creation_input_tokens\":7,\"cache_read_input_tokens\":3,\"output_tokens\":1}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"usage\":{\"output_tokens\":12}}\n\n\
event: message_stop\ndata: {}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let out = AnthropicCompatClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect("aggregate ok");

        let usage = out.usage.expect("streaming usage should be captured");
        assert_eq!(usage.input_tokens, 50);
        assert_eq!(usage.cache_creation_tokens, 7);
        assert_eq!(usage.cache_read_tokens, 3);
        assert_eq!(
            usage.output_tokens, 12,
            "message_delta output_tokens override the initial value"
        );
        assert_eq!(usage.total(), 3 + 7 + 12);
    }

    #[tokio::test]
    async fn aggregate_sse_stream_kimi_finalizes_cache_usage_in_message_delta() {
        // Anthropic-compatible endpoints (verified against kimi) send zeroed
        // cache/input counts in message_start and only report the real,
        // authoritative cache_read/cache_creation/input token counts in the
        // final message_delta event. These must not be silently dropped.
        let sse = b"event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":14593,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":0,\"output_tokens\":0}}}\n\n\
event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"OK\"}}\n\n\
event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"input_tokens\":1,\"cache_creation_input_tokens\":0,\"cache_read_input_tokens\":14592,\"output_tokens\":29}}\n\n\
event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";

        let stream = futures::stream::iter(vec![Ok::<bytes::Bytes, DriftProviderError>(
            bytes::Bytes::from_static(sse),
        )]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel::<crate::StreamDelta>();

        let out = AnthropicCompatClient::aggregate_sse_stream(Box::pin(stream), &sink)
            .await
            .expect("aggregate ok");

        let usage = out.usage.expect("streaming usage should be captured");
        assert_eq!(
            usage.cache_read_tokens, 14592,
            "cache_read_input_tokens finalized in message_delta must not be dropped"
        );
        assert_eq!(usage.cache_creation_tokens, 0);
        assert_eq!(usage.input_tokens, 1, "message_delta input_tokens overrides the placeholder");
        assert_eq!(usage.output_tokens, 29);
    }

    #[test]
    fn response_to_generate_response_maps_usage_fields() {
        let client = AnthropicCompatClient::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "test-model".to_string(),
        );

        let response = AnthropicCompatResponse {
            id: "msg_test".to_string(),
            content: vec![AnthropicCompatContentBlock::Text { text: "hello".to_string() }],
            model: "claude-3-sonnet".to_string(),
            stop_reason: Some("end_turn".to_string()),
            usage: AnthropicCompatUsage {
                input_tokens: 100,
                output_tokens: 20,
                cache_creation_input_tokens: 3,
                cache_read_input_tokens: 5,
            },
        };

        let result = client.response_to_generate_response(&response).unwrap();

        let usage = result.usage.expect("usage must be Some on the compat path");
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cache_creation_tokens, 3);
        assert_eq!(usage.cache_read_tokens, 5);
        // total = cache_read + cache_creation + output
        assert_eq!(usage.total(), 28);
    }

    // ========================================================================
    // Native block serialization tests
    // ========================================================================

    use aisdk::core::language_model::LanguageModelResponseContentType as C;
    use aisdk::core::messages::{AssistantMessage, Message, UserMessage};
    use aisdk::core::tools::{ToolCallInfo, ToolDetails, ToolResultInfo};

    fn native_client() -> AnthropicCompatClient {
        AnthropicCompatClient::new(
            "https://api.example.com".to_string(),
            "test-key".to_string(),
            "test-model".to_string(),
        )
    }

    fn tool_call_info(name: &str, id: &str, input: serde_json::Value) -> ToolCallInfo {
        let mut info = ToolCallInfo::new(name);
        info.id(id);
        info.input(input);
        info
    }

    fn content_json(msg: &AnthropicCompatMessage) -> serde_json::Value {
        serde_json::to_value(&msg.content).expect("content serializes")
    }

    #[test]
    fn native_assistant_text_plus_two_tool_calls_merges_into_ordered_blocks() {
        // drift emits one assistant message per tool call (plus a separate text
        // message); the native serializer must merge them into ONE assistant
        // message with [text, tool_use, tool_use] in original order.
        let client = native_client();
        let messages: Messages = vec![
            Message::User(UserMessage::new("check both cities")),
            Message::Assistant(AssistantMessage::new(C::Text("On it.".to_string()), None)),
            Message::Assistant(AssistantMessage::new(
                C::ToolCall(tool_call_info(
                    "get_weather",
                    "call-1",
                    serde_json::json!({"city":"SF"}),
                )),
                None,
            )),
            Message::Assistant(AssistantMessage::new(
                C::ToolCall(tool_call_info(
                    "get_weather",
                    "call-2",
                    serde_json::json!({"city":"NYC"}),
                )),
                None,
            )),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        assert_eq!(request.messages.len(), 2, "user + one merged assistant message");

        let assistant = &request.messages[1];
        assert_eq!(assistant.role, "assistant");
        let blocks = content_json(assistant);
        assert_eq!(
            blocks,
            serde_json::json!([
                {"type": "text", "text": "On it."},
                {"type": "tool_use", "id": "call-1", "name": "get_weather", "input": {"city": "SF"}},
                {"type": "tool_use", "id": "call-2", "name": "get_weather", "input": {"city": "NYC"}},
            ])
        );
    }

    #[test]
    fn native_tool_result_block_matches_tool_use_id_and_error_flag() {
        let client = native_client();
        let messages: Messages = vec![
            Message::Assistant(AssistantMessage::new(
                C::ToolCall(tool_call_info("read", "call-9", serde_json::json!({"path":"/a"}))),
                None,
            )),
            Message::Tool(ToolResultInfo {
                tool: ToolDetails { name: "read".into(), id: "call-9".into() },
                output: Ok(serde_json::json!({"content": "file body"})),
                ..Default::default()
            }),
            Message::Tool(ToolResultInfo {
                tool: ToolDetails { name: "read".into(), id: "call-9".into() },
                output: Err(aisdk::error::Error::ToolCallError("permission denied".into())),
                ..Default::default()
            }),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        assert_eq!(request.messages.len(), 2);
        assert_eq!(request.messages[0].role, "assistant");

        let user = &request.messages[1];
        assert_eq!(user.role, "user");
        let blocks = content_json(user);
        // Both tool results merge into the single following user turn.
        assert_eq!(
            blocks,
            serde_json::json!([
                {
                    "type": "tool_result",
                    "tool_use_id": "call-9",
                    "content": "{\"content\":\"file body\"}",
                    "is_error": false,
                },
                {
                    "type": "tool_result",
                    "tool_use_id": "call-9",
                    "content": "Error: Tool error: permission denied",
                    "is_error": true,
                },
            ])
        );
    }

    #[test]
    fn native_user_message_with_image_media_emits_image_then_text_blocks() {
        use aisdk::core::messages::{MediaContent, UserMessage};
        let client = native_client();
        let messages: Messages = vec![Message::User(UserMessage::with_media(
            "what is this?",
            vec![MediaContent::new("aGVsbG8=", "image/png")],
        ))];

        let request = client.build_request(&messages, None, false, None, None);
        let blocks = content_json(&request.messages[0]);
        let arr = blocks.as_array().expect("block array");
        assert_eq!(arr.len(), 2, "image block + text block");
        assert_eq!(arr[0]["type"], "image");
        assert_eq!(arr[0]["source"]["type"], "base64");
        assert_eq!(arr[0]["source"]["media_type"], "image/png");
        assert_eq!(arr[0]["source"]["data"], "aGVsbG8=");
        assert_eq!(arr[1]["type"], "text");
        assert_eq!(arr[1]["text"], "what is this?");
    }

    #[test]
    fn native_tool_result_with_image_media_embeds_image_block() {
        use aisdk::core::messages::MediaContent;
        let client = native_client();
        let messages: Messages = vec![Message::Tool(ToolResultInfo {
            tool: ToolDetails { name: "media_read".into(), id: "call-1".into() },
            output: Ok(serde_json::json!({"path": "photo.png"})),
            media: vec![MediaContent::new("aW1hZ2U=", "image/jpeg")],
        })];

        let request = client.build_request(&messages, None, false, None, None);
        let blocks = content_json(&request.messages[0]);
        let arr = blocks.as_array().expect("block array");
        assert_eq!(arr[0]["type"], "tool_result");
        let inner = arr[0]["content"].as_array().expect("tool_result content is a block array");
        assert_eq!(inner.len(), 2, "text block + image block");
        assert_eq!(inner[0]["type"], "text");
        assert_eq!(inner[1]["type"], "image");
        assert_eq!(inner[1]["source"]["media_type"], "image/jpeg");
        assert_eq!(inner[1]["source"]["data"], "aW1hZ2U=");
    }

    #[test]
    fn native_tool_use_only_assistant_has_no_empty_text_block() {
        let client = native_client();
        let messages: Messages = vec![Message::Assistant(AssistantMessage::new(
            C::ToolCall(tool_call_info("search", "call-1", serde_json::json!({"q":"rust"}))),
            None,
        ))];

        let request = client.build_request(&messages, None, false, None, None);
        let blocks = content_json(&request.messages[0]);
        assert_eq!(
            blocks,
            serde_json::json!([
                {"type": "tool_use", "id": "call-1", "name": "search", "input": {"q": "rust"}}
            ]),
            "no placeholder text block may precede the tool_use block"
        );
    }

    #[test]
    fn native_empty_assistant_message_is_skipped() {
        let client = native_client();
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
    fn native_reasoned_response_emits_reasoning_text_then_tool_uses() {
        // Reasoning stays a plain text block (no thinking blocks: unsigned
        // thinking is rejected/ignored by endpoints), followed by the reply
        // text and the tool_use blocks, in that order.
        let client = native_client();
        let messages: Messages = vec![Message::Assistant(AssistantMessage::new(
            C::ReasonedResponse {
                reasoning: "let me think".to_string(),
                text: "answer".to_string(),
                tool_calls: vec![tool_call_info("search", "call-1", serde_json::json!({}))],
                extensions: Default::default(),
            },
            None,
        ))];

        let request = client.build_request(&messages, None, false, None, None);
        let blocks = content_json(&request.messages[0]);
        assert_eq!(
            blocks,
            serde_json::json!([
                {"type": "text", "text": "let me think"},
                {"type": "text", "text": "answer"},
                {"type": "tool_use", "id": "call-1", "name": "search", "input": {}},
            ])
        );
    }

    #[test]
    fn native_tool_call_with_empty_id_synthesizes_matching_ids() {
        // Degenerate upstream state: neither the tool_use nor its tool_result
        // carries an id. The serializer mints a placeholder id and reuses it
        // for the result so the pair still matches on the wire.
        let client = native_client();
        let messages: Messages = vec![
            Message::Assistant(AssistantMessage::new(
                C::ToolCall(tool_call_info("search", "", serde_json::json!({}))),
                None,
            )),
            Message::Tool(ToolResultInfo {
                tool: ToolDetails { name: "search".into(), id: String::new() },
                output: Ok(serde_json::json!("done")),
                ..Default::default()
            }),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        let assistant_blocks = content_json(&request.messages[0]);
        let minted = assistant_blocks[0]["id"].as_str().expect("id minted");
        assert!(minted.starts_with("toolu_drift_"), "placeholder id, got: {minted}");
        let user_blocks = content_json(&request.messages[1]);
        assert_eq!(user_blocks[0]["tool_use_id"], minted, "result references the minted id");
    }

    #[test]
    fn native_multi_turn_trajectory_serializes_in_canonical_shape() {
        // user → assistant(text + tool_use) → tool_result → assistant text:
        // the full agent loop must round-trip as native blocks with matching ids.
        let client = native_client();
        let messages: Messages = vec![
            Message::User(UserMessage::new("what's in /tmp/x?")),
            Message::Assistant(AssistantMessage::new(C::Text("Let me look.".into()), None)),
            Message::Assistant(AssistantMessage::new(
                C::ToolCall(tool_call_info("read", "call-1", serde_json::json!({"path":"/tmp/x"}))),
                None,
            )),
            Message::Tool(ToolResultInfo {
                tool: ToolDetails { name: "read".into(), id: "call-1".into() },
                output: Ok(serde_json::json!({"content": "hello"})),
                ..Default::default()
            }),
            Message::Assistant(AssistantMessage::new(C::Text("It contains hello.".into()), None)),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        let roles: Vec<&str> = request.messages.iter().map(|m| m.role.as_str()).collect();
        assert_eq!(roles, vec!["user", "assistant", "user", "assistant"]);

        let json = serde_json::to_value(&request.messages).expect("messages serialize");
        assert_eq!(
            json[0]["content"][0],
            serde_json::json!({"type":"text","text":"what's in /tmp/x?"})
        );
        assert_eq!(
            json[1]["content"],
            serde_json::json!([
                {"type":"text","text":"Let me look."},
                {"type":"tool_use","id":"call-1","name":"read","input":{"path":"/tmp/x"}},
            ])
        );
        assert_eq!(
            json[2]["content"],
            serde_json::json!([
                {"type":"tool_result","tool_use_id":"call-1","content":"{\"content\":\"hello\"}","is_error":false}
            ])
        );
        assert_eq!(
            json[3]["content"][0],
            serde_json::json!({"type":"text","text":"It contains hello."})
        );
    }

    // ========================================================================
    // Flattened (legacy) wire format regression tests
    // ========================================================================

    #[test]
    fn flatten_tool_messages_keeps_legacy_text_format() {
        let client = native_client().with_flatten_tool_messages(true);
        let messages: Messages = vec![
            Message::User(UserMessage::new("weather?")),
            Message::Assistant(AssistantMessage::new(
                C::ToolCall(tool_call_info(
                    "get_weather",
                    "call-1",
                    serde_json::json!({"city":"SF"}),
                )),
                None,
            )),
            Message::Tool(ToolResultInfo {
                tool: ToolDetails { name: "get_weather".into(), id: "call-1".into() },
                output: Ok(serde_json::json!({"temp": 18})),
                ..Default::default()
            }),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        assert_eq!(request.messages.len(), 3, "flattened format never merges messages");

        let user = content_json(&request.messages[0]);
        assert_eq!(user, serde_json::json!("weather?"));

        let assistant = content_json(&request.messages[1]);
        let text = assistant.as_str().expect("flattened content is a plain string");
        assert!(text.contains("get_weather") && text.contains("SF"), "got: {text}");

        let tool = content_json(&request.messages[2]);
        let text = tool.as_str().expect("flattened tool result is a plain string");
        assert!(text.contains("Tool result for get_weather"), "got: {text}");
        assert!(text.contains("\"temp\":18"), "got: {text}");
    }

    #[test]
    fn flatten_tool_messages_empty_assistant_is_still_skipped() {
        let client = native_client().with_flatten_tool_messages(true);
        let messages: Messages = vec![
            Message::User(UserMessage::new("hi")),
            Message::Assistant(AssistantMessage::new(C::Text(String::new()), None)),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        assert_eq!(request.messages.len(), 1);
        assert_eq!(request.messages[0].role, "user");
    }

    #[test]
    fn native_wire_json_matches_anthropic_block_schema() {
        // End-to-end check of the exact serialized request body shape.
        let client = native_client();
        let messages: Messages = vec![
            Message::Assistant(AssistantMessage::new(
                C::ToolCall(tool_call_info("search", "toolu_01", serde_json::json!({"q":"rust"}))),
                None,
            )),
            Message::Tool(ToolResultInfo {
                tool: ToolDetails { name: "search".into(), id: "toolu_01".into() },
                output: Ok(serde_json::json!("3 hits")),
                ..Default::default()
            }),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");
        assert_eq!(
            json["messages"],
            serde_json::json!([
                {
                    "role": "assistant",
                    "content": [
                        {"type": "tool_use", "id": "toolu_01", "name": "search", "input": {"q": "rust"}}
                    ]
                },
                {
                    "role": "user",
                    "content": [
                        {"type": "tool_result", "tool_use_id": "toolu_01", "content": "\"3 hits\"", "is_error": false}
                    ]
                }
            ])
        );
    }

    // ========================================================================
    // cache_control wire format tests
    // ========================================================================

    #[test]
    fn compat_system_is_array_with_plain_ephemeral_cache_control() {
        use aisdk::core::messages::SystemMessage;

        let client = native_client();
        let messages: Messages = vec![Message::System(SystemMessage::new("Be helpful."))];

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");

        let system = &json["system"];
        assert!(system.is_array(), "compat system must serialize as a block array");
        // Compat endpoints are not Anthropic first-party: NO billing header and
        // NO OAuth identity block. The single block is the main instructions.
        assert_eq!(system.as_array().unwrap().len(), 1);
        assert_eq!(system[0]["type"], "text");
        assert_eq!(system[0]["text"], "Be helpful.");
        assert_eq!(system[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(system[0]["cache_control"]["ttl"], "1h");
        // `scope:"global"` is an Anthropic extension that compat endpoints either
        // ignore or fold into the cache key (verified against kimi: it breaks the
        // cache match). It must NOT be emitted.
        assert!(
            system[0]["cache_control"].get("scope").is_none(),
            "compat must not emit scope: got {}",
            system[0]["cache_control"]
        );
    }

    #[test]
    fn compat_system_excludes_billing_header_and_identity() {
        use aisdk::core::messages::SystemMessage;

        let client = native_client();
        let messages: Messages = vec![Message::System(SystemMessage::new("Instructions."))];

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");

        let text = json["system"].to_string();
        assert!(!text.contains("x-anthropic-billing-header"), "billing header leaks: {text}");
        assert!(!text.contains("Claude Code"), "identity block leaks: {text}");
    }

    #[test]
    fn compat_tool_documentation_is_a_second_cached_system_block() {
        use aisdk::core::messages::SystemMessage;

        let mut client = native_client();
        client.tool_documentation = Some("TOOL DOCS".to_string());
        let messages: Messages = vec![Message::System(SystemMessage::new("Be helpful."))];

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");

        let system = &json["system"];
        assert_eq!(system.as_array().unwrap().len(), 2);
        assert_eq!(system[1]["text"], "TOOL DOCS");
        assert_eq!(system[1]["cache_control"]["type"], "ephemeral");
        assert!(system[1]["cache_control"].get("scope").is_none());
    }

    #[test]
    fn compat_marks_only_last_block_of_last_assistant_message() {
        use aisdk::core::messages::SystemMessage;

        let client = native_client();
        let messages: Messages = vec![
            Message::System(SystemMessage::new("sys")),
            Message::User(UserMessage::new("u1")),
            Message::Assistant(AssistantMessage::new(C::Text("reasoning".into()), None)),
            Message::Assistant(AssistantMessage::new(C::Text("answer".into()), None)),
            Message::User(UserMessage::new("u2")),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request.messages).expect("messages serialize");

        // The two assistant text messages merge into one assistant message with
        // two blocks. Only the LAST block carries the breakpoint.
        let assistant = &json[1];
        assert_eq!(assistant["role"], "assistant");
        let blocks = assistant["content"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert!(blocks[0].get("cache_control").is_none(), "first block must not be marked");
        assert_eq!(blocks[1]["cache_control"]["type"], "ephemeral");
        assert!(blocks[1]["cache_control"].get("scope").is_none());
    }

    #[test]
    fn compat_respects_four_block_cache_control_cap() {
        use aisdk::core::messages::SystemMessage;

        let mut client = native_client();
        client.tool_documentation = Some("docs".to_string());
        let messages: Messages = vec![
            Message::System(SystemMessage::new("sys")),
            Message::User(UserMessage::new("u1")),
            Message::Assistant(AssistantMessage::new(C::Text("a1".into()), None)),
            Message::User(UserMessage::new("u2")),
            Message::Assistant(AssistantMessage::new(C::Text("a2".into()), None)),
            Message::User(UserMessage::new("u3")),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");

        // Count every cache_control marker across system + messages.
        let mut count = 0;
        for b in json["system"].as_array().unwrap() {
            if b.get("cache_control").is_some() {
                count += 1;
            }
        }
        for m in json["messages"].as_array().unwrap() {
            if let Some(blocks) = m["content"].as_array() {
                for b in blocks {
                    if b.get("cache_control").is_some() {
                        count += 1;
                    }
                }
            }
        }
        assert!(count <= 4, "cache_control markers must not exceed 4, got {count}");
    }

    #[test]
    fn compat_no_message_cache_control_without_system() {
        let client = native_client();
        let messages: Messages = vec![
            Message::User(UserMessage::new("u1")),
            Message::Assistant(AssistantMessage::new(C::Text("a1".into()), None)),
            Message::User(UserMessage::new("u2")),
        ];

        let request = client.build_request(&messages, None, false, None, None);
        let json = serde_json::to_value(&request).expect("request serializes");

        assert!(json.get("system").is_none());
        for m in json["messages"].as_array().unwrap() {
            if let Some(blocks) = m["content"].as_array() {
                for b in blocks {
                    assert!(
                        b.get("cache_control").is_none(),
                        "no message cache_control without system context"
                    );
                }
            }
        }
    }

    // ========================================================================
    // build_http_client tests
    // ========================================================================

    #[test]
    fn test_build_http_client_no_proxy() {
        let client = AnthropicCompatClient::new(
            "https://api.example.com".into(),
            "sk-test".into(),
            "model".into(),
        );
        let result = client.build_http_client();
        assert!(result.is_ok(), "client without proxy should build: {:?}", result.err());
    }

    #[test]
    fn test_build_http_client_with_http_proxy() {
        let client = AnthropicCompatClient::new(
            "https://api.example.com".into(),
            "sk-test".into(),
            "model".into(),
        )
        .with_http_proxy("http://127.0.0.1:7890".into());
        let result = client.build_http_client();
        assert!(result.is_ok(), "client with proxy should build: {:?}", result.err());
    }

    #[test]
    fn test_build_http_client_with_invalid_proxy_url() {
        let client = AnthropicCompatClient::new(
            "https://api.example.com".into(),
            "sk-test".into(),
            "model".into(),
        )
        .with_http_proxy("".into());
        let err = client.build_http_client().expect_err("should fail on bad URL");
        let msg = format!("{err}");
        assert!(
            msg.contains("bad http_proxy") || msg.contains("builder error"),
            "expected proxy error, got: {msg}"
        );
    }
}
