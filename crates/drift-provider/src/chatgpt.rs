//! ChatGPT-subscription backend client.
//!
//! Targets `https://chatgpt.com/backend-api/codex/responses` using a
//! ChatGPT Plus/Pro/Business/Enterprise subscription's OAuth bearer token
//! instead of a pay-per-token OpenAI API key. Credentials are read (and
//! refreshed) from drift's own credential file via [`crate::chatgpt_auth`]
//! -- see that module's doc for drift's own independent login flow.
//!
//! The wire format is the OpenAI Responses API (`POST /responses`,
//! `text/event-stream` SSE), the same shape `aisdk`'s own `openai` provider
//! already speaks against `api.openai.com` -- this client reimplements just
//! the request/response (de)serialization rather than routing through
//! aisdk's `OpenAI<DynamicModel>`, because the ChatGPT backend needs a
//! dynamically-refreshed bearer token and an extra `chatgpt-account-id`
//! header that aisdk's static `api_key`-at-construction-time builder has no
//! hook for.

use crate::{DriftProviderError, DriftProviderResult, GenerateResponse, ToolCall};
use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::messages::{Message, Messages};
use aisdk::core::tools::ToolList;
use futures::Stream;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::pin::Pin;

/// Codex's own HTTP client identity header. The ChatGPT backend is Codex's
/// own backend; sending the same `originator` Codex itself sends keeps
/// drift's requests indistinguishable from Codex CLI's at the transport
/// level, which is the actual compatibility surface being emulated here
/// (this is not a secret or an attempt to misrepresent drift -- it is the
/// documented, openly-published value Codex's own open-source client
/// sends; see `codex-rs/login/src/auth/default_client.rs`,
/// `DEFAULT_ORIGINATOR`).
const ORIGINATOR: &str = "codex_cli_rs";

/// ChatGPT-subscription backend client.
#[derive(Debug, Clone)]
pub(crate) struct ChatGptClient {
    pub base_url: String,
    pub model: String,
    pub auth_json_path: PathBuf,
    pub http_proxy: Option<String>,
    pub https_proxy: Option<String>,
    pub custom_headers: std::collections::HashMap<String, String>,
    session_id: String,
}

impl ChatGptClient {
    pub fn new(base_url: String, model: String, auth_json_path: PathBuf) -> Self {
        Self {
            base_url,
            model,
            auth_json_path,
            http_proxy: None,
            https_proxy: None,
            custom_headers: std::collections::HashMap::new(),
            session_id: uuid::Uuid::new_v4().to_string(),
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

    pub fn with_custom_headers(
        mut self,
        headers: std::collections::HashMap<String, String>,
    ) -> Self {
        self.custom_headers = headers;
        self
    }

    pub fn name(&self) -> String {
        format!("chatgpt/{}", self.model)
    }

    fn responses_url(&self) -> String {
        format!("{}/responses", self.base_url.trim_end_matches('/'))
    }

    fn build_http_client(&self) -> DriftProviderResult<reqwest::Client> {
        let mut builder = reqwest::Client::builder();
        if let Some(ref url) = self.http_proxy {
            let proxy = reqwest::Proxy::http(url).map_err(|e| {
                DriftProviderError::InitializationError(format!("bad http_proxy URL: {e}"))
            })?;
            builder = builder.proxy(proxy);
        }
        if let Some(ref url) = self.https_proxy {
            let proxy = reqwest::Proxy::https(url).map_err(|e| {
                DriftProviderError::InitializationError(format!("bad https_proxy URL: {e}"))
            })?;
            builder = builder.proxy(proxy);
        }
        builder.build().map_err(|e| {
            DriftProviderError::InitializationError(format!("failed to build HTTP client: {e}"))
        })
    }

    /// Fetches (and refreshes, if needed) the bearer credential for this
    /// client. Split out from header application so a single credential
    /// fetch can be reused across every `send_with_retry` attempt within
    /// one call -- the credential doesn't change mid-retry-loop, only the
    /// transport attempt does.
    async fn credential(
        &self,
        http_client: &reqwest::Client,
    ) -> DriftProviderResult<crate::chatgpt_auth::ChatGptCredential> {
        crate::chatgpt_auth::load_or_refresh_credential(&self.auth_json_path, http_client).await
    }

    /// Applies auth/identity headers to `req`, given an already-fetched
    /// credential. Synchronous (unlike fetching the credential itself) so
    /// it can be called fresh inside `send_with_retry`'s rebuild closure
    /// on every attempt -- `reqwest::RequestBuilder` is consumed by
    /// `.send()` and can't be cloned/reused across retries.
    fn add_headers(
        &self,
        req: reqwest::RequestBuilder,
        credential: &crate::chatgpt_auth::ChatGptCredential,
    ) -> reqwest::RequestBuilder {
        // Content-Type is deliberately NOT set here: the caller already
        // attaches the JSON body via `RequestBuilder::json(...)`, which
        // sets `Content-Type: application/json` itself. `reqwest`'s own
        // `.header()` call *appends* rather than replaces an existing
        // header of the same name, so adding it again here previously sent
        // two `Content-Type` headers on every request -- which the
        // ChatGPT backend rejected outright with a bodyless `400
        // Unsupported content type`, misleadingly looking like an auth or
        // schema problem rather than a duplicate-header bug.
        let mut req = req
            .header("Authorization", format!("Bearer {}", credential.access_token))
            .header("Accept", "text/event-stream")
            .header("originator", ORIGINATOR)
            .header("session_id", &self.session_id)
            .header("OpenAI-Beta", "responses=experimental");
        if let Some(account_id) = credential.account_id.as_deref() {
            req = req.header("chatgpt-account-id", account_id);
        }
        self.custom_headers.iter().fold(req, |r, (k, v)| r.header(k, v))
    }

    /// Builds the OpenAI Responses API request body for this turn.
    pub fn build_request(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        stream: bool,
    ) -> ResponsesRequest {
        let mut instructions = String::new();
        let mut input: Vec<ResponsesInputItem> = Vec::new();
        let mut synth_counter: usize = 0;
        let mut synthesized_ids: std::collections::VecDeque<String> =
            std::collections::VecDeque::new();

        for msg in messages {
            match msg {
                Message::System(s) => {
                    if instructions.is_empty() {
                        instructions = s.content.clone();
                    } else {
                        instructions.push_str("\n\n");
                        instructions.push_str(&s.content);
                    }
                }
                Message::Developer(d) => {
                    if instructions.is_empty() {
                        instructions = d.clone();
                    }
                }
                Message::User(u) => {
                    let mut content: Vec<ResponsesContentItem> = u
                        .media
                        .iter()
                        .filter(|m| m.is_image())
                        .map(|m| ResponsesContentItem::InputImage {
                            image_url: format!("data:{};base64,{}", m.mime_type, m.data),
                        })
                        .collect();
                    content.push(ResponsesContentItem::InputText { text: u.content.clone() });
                    input.push(ResponsesInputItem::message("user".to_string(), content));
                }
                Message::Assistant(a) => {
                    input.extend(assistant_content_to_input_items(
                        &a.content,
                        &mut synth_counter,
                        &mut synthesized_ids,
                    ));
                }
                Message::Tool(t) => {
                    let call_id = if t.tool.id.is_empty() {
                        synthesized_ids.pop_front().unwrap_or_else(|| "call_unknown".to_string())
                    } else {
                        t.tool.id.clone()
                    };
                    let text = match &t.output {
                        Ok(v) => serde_json::to_string(v).unwrap_or_default(),
                        Err(e) => format!("Error: {e}"),
                    };
                    input.push(ResponsesInputItem::function_call_output(call_id, text));
                }
            }
        }

        let tools: Option<Vec<ResponsesTool>> = tools.map(|tool_list| {
            let guard = tool_list.tools.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .iter()
                .map(|t| ResponsesTool {
                    kind: "function".to_string(),
                    name: t.name.clone(),
                    description: Some(t.description.clone()),
                    parameters: t.input_schema.clone().to_value(),
                    strict: false,
                })
                .collect()
        });

        ResponsesRequest {
            model: self.model.clone(),
            stream,
            instructions,
            input,
            tools,
            tool_choice: "auto".to_string(),
            parallel_tool_calls: true,
            store: false,
            include: Vec::new(),
        }
    }

    /// Streaming generation. Forwards text deltas to `sink` and returns the
    /// aggregated response.
    pub(crate) async fn generate_text_with_tools_streaming(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        sink: tokio::sync::mpsc::UnboundedSender<crate::StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        let request = self.build_request(messages, tools, true);
        let url = self.responses_url();
        let client = self.build_http_client()?;
        // Fetched once per call, not per retry attempt -- see
        // `credential`'s doc for why this is safe and correct.
        let credential = self.credential(&client).await?;

        // Retries a transient transport-level failure (DNS hiccup, TCP
        // connect refused/reset, connection timeout -- reqwest's own
        // `Kind::Request`, rendered as "error sending request for url
        // (...)") with backoff before giving up. Previously this client
        // called `.send()` directly with no retry at all, unlike drift's
        // other native HTTP clients (`anthropic_native`, `anthropic_compat`)
        // which already route every request through this same helper --
        // an omission that turned a one-off network blip into a hard turn
        // failure every time, observed recurring multiple times per
        // session in practice.
        let resp = crate::retry::send_with_retry(&crate::RetryConfig::default(), || {
            self.add_headers(client.post(&url).json(&request), &credential)
        })
        .await
        .map_err(|e| DriftProviderError::InitializationError(format!("HTTP error: {e}")))?;

        let status = resp.status();
        let model_used = request.model.clone();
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
        let mut out = Self::aggregate_sse_stream(Box::pin(byte_stream), &sink).await?;
        out.model_used = Some(model_used);
        Ok(out)
    }

    /// Non-streaming generation (used when the caller has no streaming
    /// sink, e.g. warmup calls). Internally still uses the streaming
    /// endpoint and simply discards the per-delta sink, since the
    /// ChatGPT backend's Responses endpoint is SSE-only.
    pub async fn generate_text(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
    ) -> DriftProviderResult<GenerateResponse> {
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        self.generate_text_with_tools_streaming(messages, tools, tx).await
    }

    /// Aggregates an OpenAI Responses-API SSE byte stream into a
    /// `GenerateResponse`, forwarding text deltas to `sink`.
    async fn aggregate_sse_stream(
        mut byte_stream: Pin<
            Box<dyn Stream<Item = Result<bytes::Bytes, DriftProviderError>> + Send>,
        >,
        sink: &tokio::sync::mpsc::UnboundedSender<crate::StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        let mut state = SseParserState::default();
        let mut text = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut usage: Option<crate::TokenUsage> = None;

        while let Some(bytes) = byte_stream.next().await {
            let bytes = bytes?;
            state.buffer.extend_from_slice(&bytes);
            while let Some((event, data)) = parse_next_sse_event(&mut state.buffer) {
                if event == "response.output_text.delta"
                    && let Ok(delta) = serde_json::from_str::<TextDeltaEvent>(&data)
                    && !delta.delta.is_empty()
                {
                    let _ = sink.send(crate::StreamDelta::Text(delta.delta.clone()));
                    text.push_str(&delta.delta);
                } else if event == "response.output_item.done"
                    && let Ok(item_evt) = serde_json::from_str::<OutputItemDoneEvent>(&data)
                    && item_evt.item.item_type == "function_call"
                {
                    let arguments: serde_json::Value =
                        serde_json::from_str(&item_evt.item.arguments.unwrap_or_default())
                            .unwrap_or(serde_json::Value::Null);
                    tool_calls.push(ToolCall {
                        name: item_evt.item.name.unwrap_or_default(),
                        arguments,
                        id: item_evt.item.call_id,
                    });
                } else if event == "response.completed"
                    && let Ok(completed) = serde_json::from_str::<ResponseCompletedEvent>(&data)
                {
                    if let Some(u) = completed.response.usage {
                        usage = Some(crate::TokenUsage {
                            input_tokens: u
                                .input_tokens
                                .saturating_sub(u.input_tokens_details.cached_tokens)
                                as u64,
                            output_tokens: u.output_tokens as u64,
                            cache_read_tokens: u.input_tokens_details.cached_tokens as u64,
                            cache_creation_tokens: 0,
                        });
                    }
                } else if event == "response.failed" || event == "error" {
                    return Err(DriftProviderError::InitializationError(describe_sse_error_event(
                        &data,
                    )));
                }
            }
        }

        Ok(GenerateResponse {
            text,
            tool_calls,
            tool_results: Vec::new(),
            is_finished: true,
            reasoning_content: None,
            usage,
            model_used: None,
        })
    }
}

/// Converts an assistant message's content into zero or more Responses API
/// input items -- mirrors `aisdk`'s own `message_to_input_items` for the
/// `openai` provider (see `aisdk::providers::openai::conversions`), since
/// the Responses API has no "one assistant turn, several tool calls"
/// shape: each tool call is its own top-level `function_call` item.
fn assistant_content_to_input_items(
    content: &LanguageModelResponseContentType,
    synth_counter: &mut usize,
    synthesized_ids: &mut std::collections::VecDeque<String>,
) -> Vec<ResponsesInputItem> {
    let function_call_item =
        |info: &aisdk::core::tools::ToolCallInfo,
         synth_counter: &mut usize,
         synthesized_ids: &mut std::collections::VecDeque<String>| {
            let call_id = if info.tool.id.is_empty() {
                *synth_counter += 1;
                let id = format!("call_drift_chatgpt_{synth_counter}");
                synthesized_ids.push_back(id.clone());
                id
            } else {
                info.tool.id.clone()
            };
            ResponsesInputItem::function_call(
                call_id,
                info.tool.name.clone(),
                info.input.to_string(),
            )
        };

    match content {
        LanguageModelResponseContentType::Text(t) => {
            if t.is_empty() {
                vec![]
            } else {
                vec![ResponsesInputItem::message(
                    "assistant".to_string(),
                    vec![ResponsesContentItem::OutputText { text: t.clone() }],
                )]
            }
        }
        LanguageModelResponseContentType::ToolCall(info) => {
            vec![function_call_item(info, synth_counter, synthesized_ids)]
        }
        LanguageModelResponseContentType::Reasoning { .. } => vec![],
        LanguageModelResponseContentType::ReasonedResponse { text, tool_calls, .. } => {
            let mut items: Vec<ResponsesInputItem> = tool_calls
                .iter()
                .map(|tc| function_call_item(tc, synth_counter, synthesized_ids))
                .collect();
            if !text.is_empty() {
                items.push(ResponsesInputItem::message(
                    "assistant".to_string(),
                    vec![ResponsesContentItem::OutputText { text: text.clone() }],
                ));
            }
            items
        }
        LanguageModelResponseContentType::NotSupported(_) => vec![],
    }
}

// ---------------------------------------------------------------------------
// Request/response wire types (OpenAI Responses API shape)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ResponsesRequest {
    pub model: String,
    pub stream: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    pub input: Vec<ResponsesInputItem>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ResponsesTool>>,
    pub tool_choice: String,
    pub parallel_tool_calls: bool,
    pub store: bool,
    pub include: Vec<String>,
}

/// One item of the Responses API's flat `input` array. Serialized
/// `#[serde(untagged)]` with each variant carrying its own explicit `type`
/// field (rather than `#[serde(tag = "type")]` on the enum) because the
/// Responses API's `type` values (`"message"`, `"function_call"`,
/// `"function_call_output"`) don't match Rust variant naming conventions
/// cleanly and some variants (e.g. `Message`) need `type` fixed to a
/// constant string regardless of any other field -- matching the approach
/// aisdk's own `MessageItem` (`providers::openai::client::types`) uses for
/// the identical wire shape.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub(crate) enum ResponsesInputItem {
    Message {
        #[serde(rename = "type")]
        kind: MessageItemType,
        role: String,
        content: Vec<ResponsesContentItem>,
    },
    FunctionCall {
        #[serde(rename = "type")]
        kind: FunctionCallItemType,
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        #[serde(rename = "type")]
        kind: FunctionCallOutputItemType,
        call_id: String,
        output: String,
    },
}

impl ResponsesInputItem {
    fn message(role: String, content: Vec<ResponsesContentItem>) -> Self {
        Self::Message { kind: MessageItemType, role, content }
    }

    fn function_call(call_id: String, name: String, arguments: String) -> Self {
        Self::FunctionCall { kind: FunctionCallItemType, call_id, name, arguments }
    }

    fn function_call_output(call_id: String, output: String) -> Self {
        Self::FunctionCallOutput { kind: FunctionCallOutputItemType, call_id, output }
    }
}

/// Unit struct serializing as the literal string `"message"` -- see
/// [`ResponsesInputItem`]'s doc for why each variant pins its own `type`.
#[derive(Debug, Clone)]
pub(crate) struct MessageItemType;
impl Serialize for MessageItemType {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("message")
    }
}

/// Unit struct serializing as the literal string `"function_call"`.
#[derive(Debug, Clone)]
pub(crate) struct FunctionCallItemType;
impl Serialize for FunctionCallItemType {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("function_call")
    }
}

/// Unit struct serializing as the literal string `"function_call_output"`.
#[derive(Debug, Clone)]
pub(crate) struct FunctionCallOutputItemType;
impl Serialize for FunctionCallOutputItemType {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str("function_call_output")
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub(crate) enum ResponsesContentItem {
    #[serde(rename = "input_text")]
    InputText { text: String },
    #[serde(rename = "input_image")]
    InputImage { image_url: String },
    #[serde(rename = "output_text")]
    OutputText { text: String },
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ResponsesTool {
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: serde_json::Value,
    pub strict: bool,
}

#[derive(Debug, Deserialize)]
struct TextDeltaEvent {
    delta: String,
}

#[derive(Debug, Deserialize)]
struct OutputItemDoneEvent {
    item: OutputItemDone,
}

#[derive(Debug, Deserialize)]
struct OutputItemDone {
    #[serde(rename = "type")]
    item_type: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponseCompletedEvent {
    response: ResponseCompletedBody,
}

#[derive(Debug, Deserialize)]
struct ResponseCompletedBody {
    #[serde(default)]
    usage: Option<ResponsesUsage>,
}

#[derive(Debug, Default, Deserialize)]
struct ResponsesUsage {
    #[serde(default)]
    input_tokens: u32,
    #[serde(default)]
    input_tokens_details: ResponsesInputTokenDetails,
    #[serde(default)]
    output_tokens: u32,
}

#[derive(Debug, Default, Deserialize)]
struct ResponsesInputTokenDetails {
    #[serde(default)]
    cached_tokens: u32,
}

// ---------------------------------------------------------------------------
// SSE parsing (same byte-buffer algorithm as anthropic_native.rs)
// ---------------------------------------------------------------------------

/// Shape of a `response.failed`/`error` SSE event's data payload, as the
/// ChatGPT backend actually sends it -- e.g. `{"type":"error","error":
/// {"type":"invalid_request_error","code":"invalid_prompt","message":"..."}
/// ,"sequence_number":N}`. Only the fields drift surfaces to the user are
/// modeled; anything else is ignored.
#[derive(Debug, Deserialize)]
struct SseErrorEventPayload {
    #[serde(default)]
    error: Option<SseErrorDetail>,
}

#[derive(Debug, Deserialize)]
struct SseErrorDetail {
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

/// Builds a human-readable message for a `response.failed`/`error` SSE
/// event, extracting the backend's actual `error.message`/`error.code`
/// (e.g. a content-policy rejection: `code: "invalid_prompt"`, `message:
/// "your prompt was flagged as potentially violating our usage policy"`)
/// instead of dumping the raw, hard-to-read JSON event payload verbatim.
/// Falls back to the raw payload only when it doesn't parse as the
/// expected shape, so no information is lost for an unanticipated error
/// format.
fn describe_sse_error_event(data: &str) -> String {
    match serde_json::from_str::<SseErrorEventPayload>(data) {
        Ok(SseErrorEventPayload { error: Some(detail) }) if detail.message.is_some() => {
            let message = detail.message.unwrap_or_default();
            match detail.code {
                Some(code) => format!("ChatGPT backend rejected the request ({code}): {message}"),
                None => format!("ChatGPT backend rejected the request: {message}"),
            }
        }
        _ => format!("SSE error event from ChatGPT backend: {data}"),
    }
}

#[derive(Default)]
struct SseParserState {
    buffer: Vec<u8>,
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Regression: `generate_text_with_tools_streaming` previously called
    /// `.send()` directly with no retry at all, unlike drift's other
    /// native HTTP clients -- a one-off transport-level hiccup (DNS
    /// glitch, TCP connect refused/reset, connection timeout; reqwest's
    /// own `Kind::Request`, rendered as "error sending request for url
    /// (...)") turned into a hard turn failure every time instead of
    /// being retried, observed recurring multiple times per session in
    /// practice. Connecting to a closed local port is a reliable, fast way
    /// to force exactly that class of failure (connection refused) without
    /// depending on real network flakiness. This asserts the retry path is
    /// actually exercised (multiple attempts observed via elapsed time),
    /// not just that the call eventually errors.
    #[tokio::test]
    async fn generate_text_with_tools_streaming_retries_transport_failures() {
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("chatgpt_auth.json");
        std::fs::write(
            &auth_path,
            r#"{
                "access_token": "acctok",
                "refresh_token": "reftok",
                "id_token": "idtok",
                "account_id": "acct-1",
                "last_refresh": "2026-01-01T00:00:00Z"
            }"#,
        )
        .unwrap();
        // Bind then immediately drop: the port becomes a reliable "nobody's
        // listening here" target, so a connection attempt fails fast with
        // `ECONNREFUSED` (a transport-level error, not an HTTP response) --
        // the same class of failure retried in production.
        let port = {
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.local_addr().unwrap().port()
        };
        let client =
            ChatGptClient::new(format!("http://127.0.0.1:{port}"), "gpt-5".into(), auth_path);

        let messages = vec![Message::User("hi".into())];
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let start = std::time::Instant::now();
        let result = client.generate_text_with_tools_streaming(&messages, None, tx).await;

        assert!(result.is_err(), "connecting to a closed port must fail");
        // Default retry config backs off 100ms/200ms/400ms between up to 3
        // retries (see `RetryConfig::default`); even allowing for
        // scheduling slack, a single unretried attempt would return in low
        // single-digit milliseconds, while actually retrying forces this
        // well past the first backoff step.
        assert!(
            start.elapsed() >= std::time::Duration::from_millis(90),
            "expected at least one retry backoff to have elapsed, took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn parse_next_sse_event_single() {
        let mut buf = b"event: response.completed\ndata: {\"a\":1}\n\n".to_vec();
        let (event, data) = parse_next_sse_event(&mut buf).unwrap();
        assert_eq!(event, "response.completed");
        assert_eq!(data, "{\"a\":1}");
        assert!(buf.is_empty());
    }

    #[test]
    fn parse_next_sse_event_incomplete_returns_none() {
        let mut buf = b"event: response.completed\ndata: {\"a\":1}".to_vec();
        assert!(parse_next_sse_event(&mut buf).is_none());
    }

    #[test]
    fn describe_sse_error_event_extracts_message_and_code() {
        // Regression: a content-policy rejection previously surfaced as a
        // raw, hard-to-read JSON blob instead of the backend's actual
        // human-readable message.
        let data = r#"{"type":"error","error":{"type":"invalid_request_error","code":"invalid_prompt","message":"your prompt was flagged as potentially violating our usage policy","param":null},"sequence_number":265}"#;
        let msg = describe_sse_error_event(data);
        assert_eq!(
            msg,
            "ChatGPT backend rejected the request (invalid_prompt): your prompt was flagged as \
             potentially violating our usage policy"
        );
    }

    #[test]
    fn describe_sse_error_event_omits_code_when_absent() {
        let data = r#"{"type":"error","error":{"message":"something went wrong"}}"#;
        let msg = describe_sse_error_event(data);
        assert_eq!(msg, "ChatGPT backend rejected the request: something went wrong");
    }

    #[test]
    fn describe_sse_error_event_falls_back_to_raw_payload_for_unexpected_shape() {
        let data = r#"{"unexpected":"shape"}"#;
        let msg = describe_sse_error_event(data);
        assert_eq!(msg, format!("SSE error event from ChatGPT backend: {data}"));
    }

    #[test]
    fn describe_sse_error_event_falls_back_for_invalid_json() {
        let data = "not json at all";
        let msg = describe_sse_error_event(data);
        assert_eq!(msg, format!("SSE error event from ChatGPT backend: {data}"));
    }

    #[test]
    fn build_request_system_message_becomes_instructions() {
        let client = ChatGptClient::new(
            "https://chatgpt.com/backend-api/codex".into(),
            "gpt-5".into(),
            PathBuf::from("/tmp/nonexistent-auth.json"),
        );
        let messages = Message::builder().system("be helpful").user("hi").build();
        let request = client.build_request(&messages, None, true);
        assert_eq!(request.instructions, "be helpful");
        assert_eq!(request.input.len(), 1);
    }

    #[test]
    fn build_request_tool_result_becomes_function_call_output() {
        let client = ChatGptClient::new(
            "https://chatgpt.com/backend-api/codex".into(),
            "gpt-5".into(),
            PathBuf::from("/tmp/nonexistent-auth.json"),
        );
        let mut messages: Messages = Vec::new();
        messages.push(Message::User("hi".into()));
        messages.push(Message::Tool(aisdk::core::tools::ToolResultInfo {
            tool: aisdk::core::tools::ToolDetails { name: "t".into(), id: "call_1".into() },
            output: Ok(serde_json::json!({"ok": true})),
            media: vec![],
        }));
        let request = client.build_request(&messages, None, true);
        assert_eq!(request.input.len(), 2);
        match &request.input[1] {
            ResponsesInputItem::FunctionCallOutput { call_id, output, .. } => {
                assert_eq!(call_id, "call_1");
                assert!(output.contains("true"));
            }
            other => panic!("expected FunctionCallOutput, got {other:?}"),
        }
    }
}
