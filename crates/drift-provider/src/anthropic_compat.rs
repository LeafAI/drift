//! Relaxed Anthropic Messages API client for providers (MiniMax, etc.) that
//! don't return all fields that aisdk's strict Anthropic parser expects.
//!
//! Uses reqwest directly with `#[serde(default)]` on all optional response fields.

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

/// Relaxed Anthropic-compatible client.
#[derive(Debug, Clone)]
pub(crate) struct AnthropicCompatClient {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

impl AnthropicCompatClient {
    pub fn new(base_url: String, api_key: String, model: String) -> Self {
        Self { base_url, api_key, model }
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

        let client = reqwest::Client::new();
        let resp = client
            .post(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(&request)
            .send()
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

        Ok(self.response_to_generate_response(&response))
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

        let client = reqwest::Client::new();
        let resp = client
            .post(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(&request)
            .send()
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
            text,
            tool_calls,
            tool_results: Vec::new(), // compat client does not execute tools
            is_finished: true,
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
            usage,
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

        let client = reqwest::Client::new();
        let resp = client
            .post(&url)
            .header("x-api-key", &self.api_key)
            .header("anthropic-version", "2023-06-01")
            .header("content-type", "application/json")
            .json(&request)
            .send()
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
        Self::aggregate_sse_stream(Box::pin(byte_stream), &sink).await
    }

    fn build_request(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        stream: bool,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> AnthropicCompatRequest {
        let mut system: Option<String> = None;
        let mut anthropic_messages: Vec<AnthropicCompatMessage> = Vec::new();

        for msg in messages {
            match msg {
                aisdk::core::messages::Message::System(s) => {
                    system = Some(s.content.clone());
                }
                aisdk::core::messages::Message::User(u) => {
                    anthropic_messages.push(AnthropicCompatMessage {
                        role: "user".to_string(),
                        content: u.content.clone(),
                    });
                }
                aisdk::core::messages::Message::Assistant(a) => {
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
                            content,
                        });
                    }
                }
                aisdk::core::messages::Message::Tool(t) => {
                    anthropic_messages.push(AnthropicCompatMessage {
                        role: "user".to_string(),
                        content: format!(
                            "Tool result for {}: {}",
                            t.tool.name,
                            match &t.output {
                                Ok(v) => serde_json::to_string(v).unwrap_or_default(),
                                Err(e) => format!("Error: {e}"),
                            }
                        ),
                    });
                }
                aisdk::core::messages::Message::Developer(d) => {
                    if system.is_none() {
                        system = Some(d.clone());
                    }
                }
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
            temperature,
            top_p: None,
            top_k: None,
        }
    }

    fn response_to_generate_response(
        &self,
        response: &AnthropicCompatResponse,
    ) -> GenerateResponse {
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

        GenerateResponse {
            text,
            tool_calls,
            is_finished: response
                .stop_reason
                .as_deref()
                .is_some_and(|r| r == "end_turn" || r == "stop_sequence"),
            usage,
            ..Default::default()
        }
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
#[derive(Debug, Default, Deserialize)]
struct SseOutputUsage {
    #[serde(default)]
    output_tokens: usize,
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
    pub system: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<AnthropicCompatTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
}

#[derive(Debug, Serialize)]
struct AnthropicCompatMessage {
    pub role: String,
    pub content: String,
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
        assert!(!assistant.content.is_empty(), "assistant content must not be empty");
        assert!(
            assistant.content.contains("get_weather"),
            "assistant content should record the tool call name, got: {}",
            assistant.content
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

        let result = client.response_to_generate_response(&response);

        let usage = result.usage.expect("usage must be Some on the compat path");
        assert_eq!(usage.input_tokens, 100);
        assert_eq!(usage.output_tokens, 20);
        assert_eq!(usage.cache_creation_tokens, 3);
        assert_eq!(usage.cache_read_tokens, 5);
        // total = cache_read + cache_creation + output
        assert_eq!(usage.total(), 28);
    }
}
