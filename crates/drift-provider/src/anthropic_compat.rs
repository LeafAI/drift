//! Relaxed Anthropic Messages API client for providers (MiniMax, etc.) that
//! don't return all fields that aisdk's strict Anthropic parser expects.
//!
//! Uses reqwest directly with `#[serde(default)]` on all optional response fields.

use crate::{DriftProviderError, DriftProviderResult, GenerateResponse, ToolCall};
use aisdk::core::messages::Messages;
use aisdk::core::tools::ToolList;
use serde::{Deserialize, Serialize};

/// Relaxed Anthropic-compatible client.
#[derive(Debug, Clone)]
pub(crate) struct AnthropicCompatClient {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
}

impl AnthropicCompatClient {
    pub fn new(base_url: String, api_key: String, model: String) -> Self {
        Self {
            base_url,
            api_key,
            model,
        }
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
                        aisdk::core::language_model::LanguageModelResponseContentType::Text(t) => t.clone(),
                        _ => String::new(),
                    };
                    anthropic_messages.push(AnthropicCompatMessage {
                        role: "assistant".to_string(),
                        content,
                    });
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
        }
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
