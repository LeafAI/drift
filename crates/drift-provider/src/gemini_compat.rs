//! OpenAI-compatible client for Google Gemini's `/v1beta/openai/chat/completions` endpoint.
//!
//! Gemini thinking models return `tool_calls[i].extra_content.google.thought_signature` and
//! reject subsequent turns with `400 INVALID_ARGUMENT` unless that object is echoed back on
//! the matching assistant tool call. `aisdk`'s `openai_compatible` client drops unknown fields
//! on `ToolCall`, so this client talks directly to the endpoint and round-trips
//! `extra_content` through `drift_core::ProviderReplay`.

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::messages::{Message, Messages};
use aisdk::core::tools::ToolList;
use aisdk::error::Error as AiSdkError;
use futures::StreamExt;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc::UnboundedSender;

use crate::{
    DriftProviderConfig, DriftProviderError, DriftProviderResult, GenerateResponse, StreamDelta,
    TokenUsage, ToolCall,
};

const PROVIDER_ID: &str = "openai-compatible";

/// Returns true when an OpenAI-compatible base URL points at Google's Gemini endpoint.
pub(crate) fn is_gemini_openai_endpoint(base_url: &str) -> bool {
    base_url.to_ascii_lowercase().contains("generativelanguage.googleapis.com")
}

#[derive(Debug, Clone)]
pub(crate) struct GeminiCompatClient {
    base_url: String,
    api_key: String,
    model: String,
    custom_headers: HashMap<String, String>,
    extra_body: Option<Map<String, Value>>,
    default_max_tokens: Option<u32>,
    default_temperature: Option<f32>,
}

impl GeminiCompatClient {
    pub(crate) fn new(
        config: &DriftProviderConfig,
        api_key: String,
        base_url: String,
    ) -> DriftProviderResult<Self> {
        let extra_body = crate::checked_extra_body(config)?.and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        });
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            model: config.model.clone(),
            custom_headers: config.custom_headers.clone(),
            extra_body,
            default_max_tokens: config.effective_max_tokens(),
            default_temperature: config.temperature,
        })
    }

    pub(crate) fn name(&self) -> &'static str {
        PROVIDER_ID
    }

    fn endpoint_url(&self) -> String {
        if self.base_url.ends_with("/chat/completions") {
            self.base_url.clone()
        } else {
            format!("{}/chat/completions", self.base_url)
        }
    }

    fn build_http_client(&self) -> DriftProviderResult<reqwest::Client> {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| DriftProviderError::InitializationError(format!("http client: {e}")))
    }

    fn apply_headers(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req = req
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Content-Type", "application/json");
        for (k, v) in &self.custom_headers {
            req = req.header(k, v);
        }
        req
    }

    pub(crate) fn build_request(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
        stream: bool,
    ) -> Value {
        let api_messages = convert_messages(messages, &self.model);
        let mut body = Map::new();
        body.insert("model".into(), Value::String(self.model.clone()));
        body.insert("messages".into(), Value::Array(api_messages));
        body.insert("stream".into(), Value::Bool(stream));

        if stream {
            body.insert("stream_options".into(), json!({ "include_usage": true }));
        }
        if let Some(mt) = max_tokens.or(self.default_max_tokens) {
            body.insert("max_tokens".into(), Value::from(mt));
        }
        if let Some(temp) = temperature.or(self.default_temperature) {
            body.insert("temperature".into(), json!(temp));
        }

        if let Some(tool_list) = tools {
            let guard = tool_list.tools.lock().unwrap_or_else(|p| p.into_inner());
            if !guard.is_empty() {
                let mut api_tools: Vec<Value> = guard
                    .iter()
                    .map(|t| {
                        let params = t.input_schema.clone().to_value();
                        json!({
                            "type": "function",
                            "function": {
                                "name": t.name,
                                "description": t.description,
                                "parameters": params,
                            }
                        })
                    })
                    .collect();
                api_tools.sort_by(|a, b| {
                    a["function"]["name"].as_str().cmp(&b["function"]["name"].as_str())
                });
                body.insert("tools".into(), Value::Array(api_tools));
            }
        }

        if let Some(extra) = &self.extra_body {
            for (k, v) in extra {
                body.insert(k.clone(), v.clone());
            }
        }

        Value::Object(body)
    }

    pub(crate) async fn generate_text(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> DriftProviderResult<GenerateResponse> {
        let client = self.build_http_client()?;
        let body = self.build_request(messages, tools, max_tokens, temperature, false);
        let req = self.apply_headers(client.post(self.endpoint_url())).json(&body);
        let resp = req.send().await.map_err(|e| {
            DriftProviderError::AiSdkError(AiSdkError::ApiError {
                details: format!("gemini request failed: {e}"),
                status_code: e.status(),
            })
        })?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(DriftProviderError::AiSdkError(AiSdkError::ApiError {
                details: format!("gemini HTTP {status}: {text}"),
                status_code: Some(status),
            }));
        }
        let parsed: Value = serde_json::from_str(&text).map_err(|e| {
            DriftProviderError::AiSdkError(AiSdkError::ApiError {
                details: format!("gemini invalid JSON: {e}: {text}"),
                status_code: Some(status),
            })
        })?;
        Ok(parse_non_streaming_response(&parsed, &self.model))
    }

    pub(crate) async fn generate_text_with_tools_streaming(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
        sink: UnboundedSender<StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        let client = self.build_http_client()?;
        let body = self.build_request(messages, tools, max_tokens, temperature, true);
        let req = self
            .apply_headers(client.post(self.endpoint_url()))
            .header("Accept", "text/event-stream")
            .json(&body);
        let resp = req.send().await.map_err(|e| {
            DriftProviderError::AiSdkError(AiSdkError::ApiError {
                details: format!("gemini stream request failed: {e}"),
                status_code: e.status(),
            })
        })?;
        let status = resp.status();
        if !status.is_success() {
            let err_text = resp.text().await.unwrap_or_default();
            return Err(DriftProviderError::AiSdkError(AiSdkError::ApiError {
                details: format!("gemini HTTP {status}: {err_text}"),
                status_code: Some(status),
            }));
        }

        let mut acc = StreamAccumulator::default();
        let mut byte_stream = resp.bytes_stream();
        let mut buffer = String::new();

        while let Some(chunk) = byte_stream.next().await {
            let bytes = chunk.map_err(|e| {
                DriftProviderError::AiSdkError(AiSdkError::ApiError {
                    details: format!("gemini stream read failed: {e}"),
                    status_code: None,
                })
            })?;
            buffer.push_str(&String::from_utf8_lossy(&bytes));

            while let Some(nl) = buffer.find('\n') {
                let line = buffer[..nl].trim_end_matches('\r').to_string();
                buffer.drain(..=nl);
                if let Some(data) = line.strip_prefix("data:") {
                    let data = data.trim();
                    if data.is_empty() || data == "[DONE]" {
                        continue;
                    }
                    if let Ok(event) = serde_json::from_str::<Value>(data) {
                        acc.apply_event(&event, Some(&sink));
                    }
                }
            }
        }

        // Handle trailing line without newline if any.
        let tail = buffer.trim();
        if let Some(data) = tail.strip_prefix("data:") {
            let data = data.trim();
            if !data.is_empty() && data != "[DONE]" {
                if let Ok(event) = serde_json::from_str::<Value>(data) {
                    acc.apply_event(&event, Some(&sink));
                }
            }
        }

        Ok(acc.into_response(&self.model))
    }
}

fn convert_messages(messages: &Messages, model: &str) -> Vec<Value> {
    let mut out = Vec::new();
    for msg in messages {
        match msg {
            Message::System(s) => {
                out.push(json!({ "role": "system", "content": s.content }));
            }
            Message::Developer(d) => {
                out.push(json!({ "role": "system", "content": d }));
            }
            Message::User(u) => {
                if u.media.is_empty() {
                    out.push(json!({ "role": "user", "content": u.content }));
                } else {
                    let mut parts = vec![json!({ "type": "text", "text": u.content })];
                    for m in &u.media {
                        if m.is_image() {
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": {
                                    "url": format!("data:{};base64,{}", m.mime_type, m.data)
                                }
                            }));
                        }
                    }
                    out.push(json!({ "role": "user", "content": parts }));
                }
            }
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::Text(t) => {
                    if !t.is_empty() {
                        out.push(json!({ "role": "assistant", "content": t }));
                    }
                }
                LanguageModelResponseContentType::ToolCall(tc) => {
                    out.push(json!({
                        "role": "assistant",
                        "content": Value::Null,
                        "tool_calls": [{
                            "id": tc.tool.id,
                            "type": "function",
                            "function": {
                                "name": tc.tool.name,
                                "arguments": tc.input.to_string(),
                            }
                        }]
                    }));
                }
                LanguageModelResponseContentType::Reasoning { .. } => {}
                LanguageModelResponseContentType::ReasonedResponse {
                    text,
                    tool_calls,
                    extensions,
                    ..
                } => {
                    let replay = extensions.get::<drift_core::ProviderReplay>();
                    let replay_items = replay.items_for(PROVIDER_ID, model);
                    let extra_by_id: HashMap<&str, &Value> = replay_items
                        .iter()
                        .filter_map(|item| {
                            let id = item.get("tool_call_id")?.as_str()?;
                            let extra = item.get("extra_content")?;
                            Some((id, extra))
                        })
                        .collect();

                    if tool_calls.is_empty() {
                        if !text.is_empty() {
                            out.push(json!({ "role": "assistant", "content": text }));
                        }
                    } else {
                        let api_calls: Vec<Value> = tool_calls
                            .iter()
                            .enumerate()
                            .map(|(idx, tc)| {
                                let mut obj = json!({
                                    "id": tc.tool.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.tool.name,
                                        "arguments": tc.input.to_string(),
                                    }
                                });
                                let extra =
                                    extra_by_id.get(tc.tool.id.as_str()).copied().or_else(|| {
                                        replay_items
                                            .get(idx)
                                            .and_then(|item| item.get("extra_content"))
                                    });
                                if let Some(extra_val) = extra {
                                    obj["extra_content"] = extra_val.clone();
                                }
                                obj
                            })
                            .collect();
                        let content_val =
                            if text.is_empty() { Value::Null } else { Value::String(text.clone()) };
                        out.push(json!({
                            "role": "assistant",
                            "content": content_val,
                            "tool_calls": api_calls,
                        }));
                    }
                }
                LanguageModelResponseContentType::NotSupported(_) => {}
            },
            Message::Tool(t) => {
                let content = match &t.output {
                    Ok(v) => match v {
                        Value::String(s) => s.clone(),
                        other => serde_json::to_string(other).unwrap_or_default(),
                    },
                    Err(e) => format!("Error: {e}"),
                };
                out.push(json!({
                    "role": "tool",
                    "tool_call_id": t.tool.id,
                    "content": content,
                }));
            }
        }
    }
    out
}

fn parse_usage(val: &Value) -> Option<TokenUsage> {
    let usage = val.get("usage")?;
    let prompt_total = usage.get("prompt_tokens")?.as_u64().unwrap_or(0);
    let output_tokens = usage.get("completion_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cached = usage
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Some(TokenUsage {
        input_tokens: prompt_total.saturating_sub(cached),
        cache_read_tokens: cached,
        cache_creation_tokens: 0,
        output_tokens,
    })
}

fn build_replay(model: &str, replay_items: Vec<Value>) -> Option<drift_core::ProviderReplay> {
    (!replay_items.is_empty()).then(|| drift_core::ProviderReplay {
        provider: PROVIDER_ID.to_string(),
        model: model.to_string(),
        items: replay_items,
    })
}

fn parse_arguments(raw: &str) -> Value {
    if raw.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_string()))
    }
}

fn parse_non_streaming_response(resp: &Value, model: &str) -> GenerateResponse {
    let usage = parse_usage(resp);
    let msg = &resp["choices"][0]["message"];
    let text = msg.get("content").and_then(Value::as_str).unwrap_or("").to_string();
    let reasoning = msg
        .get("reasoning_content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut tool_calls = Vec::new();
    let mut replay_items = Vec::new();
    if let Some(calls) = msg.get("tool_calls").and_then(Value::as_array) {
        for call in calls {
            let id = call.get("id").and_then(Value::as_str).unwrap_or("").to_string();
            let name =
                call["function"].get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let raw_args =
                call["function"].get("arguments").and_then(Value::as_str).unwrap_or("{}");
            if let Some(extra) = call.get("extra_content") {
                replay_items.push(json!({
                    "tool_call_id": id,
                    "extra_content": extra,
                }));
            }
            tool_calls.push(ToolCall {
                name,
                arguments: parse_arguments(raw_args),
                id: (!id.is_empty()).then_some(id),
            });
        }
    }

    let is_finished = tool_calls.is_empty();
    GenerateResponse {
        text,
        tool_calls,
        tool_results: Vec::new(),
        is_finished,
        reasoning_content: reasoning,
        usage,
        model_used: None,
        provider_replay: build_replay(model, replay_items),
    }
}

#[derive(Default)]
struct ToolCallAcc {
    id: String,
    name: String,
    arguments: String,
    extra_content: Option<Value>,
}

#[derive(Default)]
struct StreamAccumulator {
    text: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, ToolCallAcc>,
    usage: Option<TokenUsage>,
}

impl StreamAccumulator {
    fn apply_event(&mut self, event: &Value, sink: Option<&UnboundedSender<StreamDelta>>) {
        if let Some(u) = parse_usage(event) {
            self.usage = Some(u);
        }
        let Some(delta) = event.get("choices").and_then(|c| c.get(0)).and_then(|c| c.get("delta"))
        else {
            return;
        };
        if let Some(r) = delta.get("reasoning_content").and_then(Value::as_str) {
            if !r.is_empty() {
                if let Some(s) = sink {
                    let _ = s.send(StreamDelta::Reasoning(r.to_string()));
                }
                self.reasoning.push_str(r);
            }
        }
        if let Some(t) = delta.get("content").and_then(Value::as_str) {
            if !t.is_empty() {
                if let Some(s) = sink {
                    let _ = s.send(StreamDelta::Text(t.to_string()));
                }
                self.text.push_str(t);
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(Value::as_array) {
            for (pos, call) in calls.iter().enumerate() {
                let idx =
                    call.get("index").and_then(Value::as_u64).map(|i| i as usize).unwrap_or(pos);
                let entry = self.tool_calls.entry(idx).or_default();
                if let Some(id) = call.get("id").and_then(Value::as_str) {
                    if !id.is_empty() {
                        entry.id = id.to_string();
                    }
                }
                if let Some(func) = call.get("function") {
                    if let Some(name) = func.get("name").and_then(Value::as_str) {
                        if !name.is_empty() {
                            entry.name.push_str(name);
                        }
                    }
                    if let Some(args) = func.get("arguments").and_then(Value::as_str) {
                        entry.arguments.push_str(args);
                    }
                }
                if let Some(extra) = call.get("extra_content") {
                    entry.extra_content = Some(extra.clone());
                }
            }
        }
    }

    fn into_response(self, model: &str) -> GenerateResponse {
        let mut tool_calls = Vec::new();
        let mut replay_items = Vec::new();
        for (_idx, tc) in self.tool_calls {
            if let Some(extra) = tc.extra_content {
                replay_items.push(json!({
                    "tool_call_id": tc.id,
                    "extra_content": extra,
                }));
            }
            tool_calls.push(ToolCall {
                name: tc.name,
                arguments: parse_arguments(&tc.arguments),
                id: (!tc.id.is_empty()).then_some(tc.id),
            });
        }
        let is_finished = tool_calls.is_empty();
        GenerateResponse {
            text: self.text,
            tool_calls,
            tool_results: Vec::new(),
            is_finished,
            reasoning_content: (!self.reasoning.is_empty()).then_some(self.reasoning),
            usage: self.usage,
            model_used: None,
            provider_replay: build_replay(model, replay_items),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aisdk::core::messages::AssistantMessage;
    use aisdk::core::tools::{ToolCallInfo, ToolDetails};
    use aisdk::extensions::Extensions;

    #[test]
    fn detects_gemini_openai_endpoint() {
        assert!(is_gemini_openai_endpoint(
            "https://generativelanguage.googleapis.com/v1beta/openai"
        ));
        assert!(!is_gemini_openai_endpoint("https://api.openai.com/v1"));
    }

    #[test]
    fn stream_accumulator_preserves_extra_content_thought_signature() {
        let mut acc = StreamAccumulator::default();
        acc.apply_event(
            &json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "call_123",
                            "type": "function",
                            "function": { "name": "get_time", "arguments": "{\"city\":\"To" },
                            "extra_content": {
                                "google": { "thought_signature": "sig_abc" }
                            }
                        }]
                    }
                }]
            }),
            None,
        );
        acc.apply_event(
            &json!({
                "choices": [{
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "function": { "arguments": "kyo\"}" }
                        }]
                    }
                }],
                "usage": {
                    "prompt_tokens": 100,
                    "completion_tokens": 20,
                    "prompt_tokens_details": { "cached_tokens": 40 }
                }
            }),
            None,
        );

        let resp = acc.into_response("gemini-4-hydrogen");
        assert_eq!(resp.tool_calls.len(), 1);
        assert_eq!(resp.tool_calls[0].id.as_deref(), Some("call_123"));
        assert_eq!(resp.tool_calls[0].arguments, json!({ "city": "Tokyo" }));
        let replay = resp.provider_replay.expect("replay must be captured");
        assert_eq!(replay.provider, PROVIDER_ID);
        assert_eq!(replay.items[0]["extra_content"]["google"]["thought_signature"], "sig_abc");
        let usage = resp.usage.expect("usage parsed");
        assert_eq!(usage.input_tokens, 60);
        assert_eq!(usage.cache_read_tokens, 40);
        assert_eq!(usage.output_tokens, 20);
    }

    #[test]
    fn convert_messages_replays_extra_content_on_matching_tool_call() {
        let extensions = Extensions::default();
        extensions.insert(drift_core::ProviderReplay {
            provider: PROVIDER_ID.to_string(),
            model: "gemini-4-hydrogen".to_string(),
            items: vec![json!({
                "tool_call_id": "call_123",
                "extra_content": { "google": { "thought_signature": "sig_abc" } }
            })],
        });
        let messages = vec![Message::Assistant(AssistantMessage {
            content: LanguageModelResponseContentType::ReasonedResponse {
                text: String::new(),
                reasoning: String::new(),
                tool_calls: vec![ToolCallInfo {
                    tool: ToolDetails { id: "call_123".into(), name: "get_time".into() },
                    input: json!({ "city": "Tokyo" }),
                    ..Default::default()
                }],
                extensions,
            },
            usage: None,
        })];

        let api_msgs = convert_messages(&messages, "gemini-4-hydrogen");
        assert_eq!(api_msgs.len(), 1);
        assert_eq!(
            api_msgs[0]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "sig_abc"
        );
    }
}
