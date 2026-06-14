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
            return Err(DriftProviderError::InitializationError(format!(
                "API error: {status} - {body}"
            )));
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
            return Err(DriftProviderError::InitializationError(format!(
                "API error: {status} - {body}"
            )));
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
                    Err(e) => return futures::future::ready(Some(Err(e))),
                };

                state.buffer.extend_from_slice(&bytes);

                let mut results = Vec::new();
                while let Some((event, data)) = parse_next_sse_event(&mut state.buffer) {
                    if let Some(text) = handle_sse_event(&event, &data) {
                        results.push(Ok(text));
                    }
                }

                if results.is_empty() {
                    futures::future::ready(None)
                } else {
                    futures::future::ready(Some(results.remove(0)))
                }
            });

        Ok(Box::pin(mapped_stream))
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
                    let content = match &a.content {
                        aisdk::core::language_model::LanguageModelResponseContentType::Text(t) => {
                            t.clone()
                        }
                        _ => String::new(),
                    };
                    anthropic_messages
                        .push(AnthropicCompatMessage { role: "assistant".to_string(), content });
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
            max_tokens: max_tokens.unwrap_or(4096),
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

        GenerateResponse {
            text,
            tool_calls,
            is_finished: response
                .stop_reason
                .as_deref()
                .is_some_and(|r| r == "end_turn" || r == "stop_sequence"),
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

fn parse_next_sse_event(buffer: &mut Vec<u8>) -> Option<(String, String)> {
    let mut event_name = String::new();
    let mut data = String::new();
    let mut event_found = false;
    let mut data_found = false;
    let mut i = 0;

    while i < buffer.len().saturating_sub(1) {
        if buffer[i] == b'\n' && buffer[i + 1] == b'\n' {
            let event_end = i + 2;
            let event_bytes = &buffer[..event_end];
            let event_str = String::from_utf8_lossy(event_bytes);

            for line in event_str.split('\n') {
                if let Some(rest) = line.strip_prefix("event: ") {
                    event_name = rest.trim().to_string();
                    event_found = true;
                } else if let Some(rest) = line.strip_prefix("data: ") {
                    data.push_str(rest.trim());
                    data_found = true;
                }
            }

            buffer.drain(..event_end);

            if event_found && data_found {
                return Some((event_name, data));
            }

            return None;
        }
        i += 1;
    }

    None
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
}
