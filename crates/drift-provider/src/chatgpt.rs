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
    pub reasoning_effort: Option<String>,
    pub(crate) thinking_profile: Option<crate::thinking::ThinkingProfile>,
}

impl ChatGptClient {
    pub fn new(base_url: String, model: String, auth_json_path: PathBuf) -> Self {
        let thinking_profile =
            crate::thinking::profile(&crate::DriftProviderConfig::new("openai-chatgpt", &model));
        Self {
            base_url,
            model,
            thinking_profile,
            auth_json_path,
            http_proxy: None,
            https_proxy: None,
            custom_headers: std::collections::HashMap::new(),
            reasoning_effort: None,
        }
    }

    pub fn with_reasoning_effort(mut self, effort: Option<String>) -> Self {
        self.reasoning_effort = effort;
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
        cache_key: &str,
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
            .header("session_id", cache_key)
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
        self.build_request_with(messages, tools, stream, true)
    }

    /// `replay` controls whether stored reasoning items are sent back. Turning it off is the
    /// recovery path when the backend rejects them.
    pub(crate) fn build_request_with(
        &self,
        messages: &Messages,
        tools: Option<&ToolList>,
        stream: bool,
        replay: bool,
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
                    if replay {
                        input.extend(
                            replayed_reasoning_items(&a.content, &self.model)
                                .into_iter()
                                .map(ResponsesInputItem::Raw),
                        );
                    }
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
                    input.push(ResponsesInputItem::function_call_output(
                        call_id,
                        function_output(text, &t.media),
                    ));
                }
            }
        }

        // Sorted by name: the backend caches the request prefix byte for byte, and the order MCP
        // tools arrive in depends on which server finished connecting first. A different order
        // after a restart or a resume would otherwise make the whole cached conversation cold.
        let tools: Option<Vec<ResponsesTool>> = tools.map(|tool_list| {
            let guard = tool_list.tools.lock().unwrap_or_else(|p| p.into_inner());
            let mut tools: Vec<ResponsesTool> = guard
                .iter()
                .map(|t| ResponsesTool {
                    kind: "function".to_string(),
                    name: t.name.clone(),
                    description: Some(t.description.clone()),
                    parameters: t.input_schema.clone().to_value(),
                    strict: false,
                })
                .collect();
            tools.sort_by(|a, b| a.name.cmp(&b.name));
            tools
        });

        let prompt_cache_key = conversation_key(messages);
        ResponsesRequest {
            model: self.model.clone(),
            stream,
            instructions,
            input,
            tools,
            tool_choice: "auto".to_string(),
            parallel_tool_calls: true,
            reasoning: self
                .thinking_profile
                .and_then(|profile| profile.selected(self.reasoning_effort.as_deref()))
                .map(|effort| ReasoningParams { effort }),
            store: false,
            include: vec!["reasoning.encrypted_content".to_string()],
            prompt_cache_key,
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
        let client = self.build_http_client()?;
        // Fetched once per call, not per retry attempt -- see
        // `credential`'s doc for why this is safe and correct.
        let credential = self.credential(&client).await?;

        let mut request = self.build_request(messages, tools, true);
        let resp = match self.post(&client, &credential, &request).await {
            Err(e) if request.replays_reasoning() && is_bad_request(&e) => {
                tracing::warn!(
                    "ChatGPT backend rejected replayed reasoning items; retrying this call without them"
                );
                request = self.build_request_with(messages, tools, true, false);
                self.post(&client, &credential, &request).await?
            }
            other => other?,
        };

        let model_used = request.model.clone();
        let byte_stream = resp.bytes_stream().map(|r| {
            r.map_err(|e| DriftProviderError::InitializationError(format!("Stream error: {e}")))
        });
        let mut out = Self::aggregate_sse_stream(Box::pin(byte_stream), &sink).await?;
        out.model_used = Some(model_used.clone());
        if let Some(replay) = out.provider_replay.as_mut() {
            replay.model = model_used;
        }
        Ok(out)
    }

    /// Sends one request. Only definite connection-establishment failures are retried: a reset
    /// after the POST may mean the backend already started generating, and resubmitting it would
    /// pay for the same work twice.
    async fn post(
        &self,
        client: &reqwest::Client,
        credential: &crate::chatgpt_auth::ChatGptCredential,
        request: &ResponsesRequest,
    ) -> DriftProviderResult<reqwest::Response> {
        let url = self.responses_url();
        let cache_key = request.prompt_cache_key.clone().unwrap_or_default();
        let resp = crate::retry::send_generation_with_retry(&crate::RetryConfig::default(), || {
            self.add_headers(client.post(&url).json(request), credential, &cache_key)
        })
        .await
        .map_err(|e| DriftProviderError::InitializationError(format!("HTTP error: {e}")))?;

        let status = resp.status();
        if status.is_success() {
            return Ok(resp);
        }
        let body = resp.text().await.map_err(|e| {
            DriftProviderError::InitializationError(format!("Failed to read response: {e}"))
        })?;
        Err(DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: format!("API error: {status} - {body}"),
            status_code: Some(status),
        }))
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
        let mut reasoning_items: Vec<serde_json::Value> = Vec::new();

        while let Some(bytes) = byte_stream.next().await {
            let bytes = bytes?;
            state.buffer.extend_from_slice(&bytes);
            while let Some((event, data)) = parse_next_sse_event(&mut state.buffer) {
                if matches!(
                    event.as_str(),
                    "response.function_call_arguments.delta"
                        | "response.reasoning_summary_text.delta"
                        | "response.reasoning_text.delta"
                ) {
                    let _ = sink.send(crate::StreamDelta::Activity);
                }
                if event == "response.output_text.delta"
                    && let Ok(delta) = serde_json::from_str::<TextDeltaEvent>(&data)
                    && !delta.delta.is_empty()
                {
                    let _ = sink.send(crate::StreamDelta::Text(delta.delta.clone()));
                    text.push_str(&delta.delta);
                } else if event == "response.output_item.done"
                    && let Some(item) = completed_reasoning_item(&data)
                {
                    reasoning_items.push(item);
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
                        tracing::info!(
                            target: "drift::usage_diagnostics",
                            input_tokens_total = u.input_tokens,
                            input_tokens = u.token_usage().input_tokens,
                            cache_read_tokens = u.input_tokens_details.cached_tokens,
                            output_tokens = u.output_tokens,
                            reasoning_tokens = u.reasoning_tokens(),
                            "chatgpt_response_completed"
                        );
                        usage = Some(u.token_usage());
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
            truncated: false,
            reasoning_content: None,
            usage,
            model_used: None,
            provider_replay: (!reasoning_items.is_empty()).then(|| drift_core::ProviderReplay {
                provider: PROVIDER_ID.to_string(),
                model: String::new(),
                items: reasoning_items,
            }),
        })
    }
}

const PROVIDER_ID: &str = "openai-chatgpt";

/// The finished reasoning item of an `output_item.done` event, when it carries encrypted state
/// worth sending back.
fn completed_reasoning_item(data: &str) -> Option<serde_json::Value> {
    let event: serde_json::Value = serde_json::from_str(data).ok()?;
    let item = event.get("item")?;
    let is_reasoning = item.get("type").and_then(|t| t.as_str()) == Some("reasoning");
    let encrypted =
        item.get("encrypted_content").and_then(|c| c.as_str()).is_some_and(|c| !c.is_empty());
    (is_reasoning && encrypted).then(|| item.clone())
}

fn is_bad_request(error: &DriftProviderError) -> bool {
    matches!(
        error,
        DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            status_code: Some(status), ..
        }) if *status == reqwest::StatusCode::BAD_REQUEST
    )
}

/// Identifies one conversation for the backend's prompt cache. The first user message never
/// changes while a conversation grows, so every request of it shares a key; a fresh client id per
/// process (the previous behaviour) made each restart and each resumed session start cold.
fn conversation_key(messages: &Messages) -> Option<String> {
    use sha2::{Digest, Sha256};
    let first = messages.iter().find_map(|m| match m {
        Message::User(u) => Some(u.content.as_str()),
        _ => None,
    })?;
    let digest = Sha256::digest(first.as_bytes());
    let hex: String = digest.iter().take(16).map(|b| format!("{b:02x}")).collect();
    Some(format!("drift-{hex}"))
}

/// Images a tool returned (a screenshot, a media read) travel with its text; dropping them made
/// the model ask for the same image again.
fn function_output(text: String, media: &[aisdk::core::messages::MediaContent]) -> FunctionOutput {
    let images: Vec<ResponsesContentItem> = media
        .iter()
        .filter(|m| m.is_image())
        .map(|m| ResponsesContentItem::InputImage {
            image_url: format!("data:{};base64,{}", m.mime_type, m.data),
        })
        .collect();
    if images.is_empty() {
        return FunctionOutput::Text(text);
    }
    let mut items = vec![ResponsesContentItem::InputText { text }];
    items.extend(images);
    FunctionOutput::Items(items)
}

/// Reasoning items stored with this turn that the current model may be sent back.
fn replayed_reasoning_items(
    content: &LanguageModelResponseContentType,
    model: &str,
) -> Vec<serde_json::Value> {
    match content {
        LanguageModelResponseContentType::ReasonedResponse { extensions, .. } => extensions
            .get::<drift_core::ProviderReplay>()
            .items_for(PROVIDER_ID, model)
            .iter()
            .map(strip_server_ids)
            .collect(),
        _ => Vec::new(),
    }
}

/// `store:false` keeps nothing server-side, so a server item id can only point at nothing.
fn strip_server_ids(item: &serde_json::Value) -> serde_json::Value {
    let mut item = item.clone();
    if let Some(object) = item.as_object_mut() {
        object.remove("id");
    }
    item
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ReasoningParams>,
    pub store: bool,
    pub include: Vec<String>,
    /// Groups requests of one conversation so the backend can reuse its cached prefix.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
}

impl ResponsesRequest {
    fn replays_reasoning(&self) -> bool {
        self.input.iter().any(|item| matches!(item, ResponsesInputItem::Raw(_)))
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct ReasoningParams {
    pub effort: String,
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
        output: FunctionOutput,
    },
    /// An item the provider produced and expects back unchanged (a reasoning item).
    Raw(serde_json::Value),
}

/// A tool result: plain text, or text plus images when the tool returned any.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(untagged)]
pub(crate) enum FunctionOutput {
    Text(String),
    Items(Vec<ResponsesContentItem>),
}

impl ResponsesInputItem {
    fn message(role: String, content: Vec<ResponsesContentItem>) -> Self {
        Self::Message { kind: MessageItemType, role, content }
    }

    fn function_call(call_id: String, name: String, arguments: String) -> Self {
        Self::FunctionCall { kind: FunctionCallItemType, call_id, name, arguments }
    }

    fn function_call_output(call_id: String, output: FunctionOutput) -> Self {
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

#[derive(Debug, Clone, Serialize, PartialEq)]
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
    #[serde(default)]
    output_tokens_details: Option<ResponsesOutputTokenDetails>,
}

impl ResponsesUsage {
    fn reasoning_tokens(&self) -> Option<u64> {
        self.output_tokens_details.as_ref().and_then(|details| details.reasoning_tokens)
    }

    fn token_usage(&self) -> crate::TokenUsage {
        crate::TokenUsage {
            input_tokens: self.input_tokens.saturating_sub(self.input_tokens_details.cached_tokens)
                as u64,
            output_tokens: self.output_tokens as u64,
            cache_read_tokens: self.input_tokens_details.cached_tokens as u64,
            cache_creation_tokens: 0,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct ResponsesOutputTokenDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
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
        use base64::Engine as _;
        let dir = tempfile::tempdir().unwrap();
        let auth_path = dir.path().join("chatgpt_auth.json");
        let exp =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
                + 100_000;
        let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none"}"#);
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::json!({"exp": exp}).to_string());
        let access_token = format!("{header}.{payload}.");
        let auth_json = serde_json::json!({
            "access_token": access_token,
            "refresh_token": "reftok",
            "id_token": "idtok",
            "account_id": "acct-1",
            "last_refresh": "2026-01-01T00:00:00Z"
        });
        std::fs::write(&auth_path, auth_json.to_string()).unwrap();
        // Port 9 (IANA discard, privileged < 1024) is never bound by parallel
        // tests, so connecting to it reliably fails fast with `ECONNREFUSED`
        // (a transport-level connect error) -- the same class of failure
        // retried in production.
        let client = ChatGptClient::new("http://127.0.0.1:9".into(), "gpt-5".into(), auth_path);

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
    fn completed_usage_extracts_reasoning_without_changing_token_totals() {
        let event: ResponseCompletedEvent = serde_json::from_value(serde_json::json!({
            "response": {"usage": {
                "input_tokens": 100, "input_tokens_details": {"cached_tokens": 60},
                "output_tokens": 30, "output_tokens_details": {"reasoning_tokens": 20}
            }}
        }))
        .unwrap();
        let usage = event.response.usage.unwrap();
        assert_eq!(usage.reasoning_tokens(), Some(20));
        assert_eq!(
            usage.token_usage(),
            crate::TokenUsage {
                input_tokens: 40,
                output_tokens: 30,
                cache_read_tokens: 60,
                cache_creation_tokens: 0,
            }
        );
    }

    #[test]
    fn completed_usage_defaults_preserve_legacy_payloads() {
        for details in [serde_json::json!({}), serde_json::json!({"output_tokens_details": null})] {
            let usage: ResponsesUsage = serde_json::from_value(details).unwrap();
            assert_eq!(usage.reasoning_tokens(), None);
            assert_eq!(usage.token_usage(), crate::TokenUsage::default());
        }
        let event: ResponseCompletedEvent = serde_json::from_str(r#"{"response":{}}"#).unwrap();
        assert!(event.response.usage.is_none());
    }

    #[test]
    fn completed_usage_zero_reasoning_and_saturating_cache() {
        let usage: ResponsesUsage = serde_json::from_value(serde_json::json!({
            "input_tokens": 2, "input_tokens_details": {"cached_tokens": 3},
            "output_tokens_details": {"reasoning_tokens": 0}
        }))
        .unwrap();
        assert_eq!(usage.reasoning_tokens(), Some(0));
        assert_eq!(usage.token_usage().input_tokens, 0);
        let usage: ResponsesUsage = serde_json::from_value(serde_json::json!({
            "output_tokens_details": {"future_field": true}
        }))
        .unwrap();
        assert_eq!(usage.reasoning_tokens(), None);
    }

    #[tokio::test]
    async fn completed_usage_mock_stream_preserves_response_usage() {
        let payload = b"event: response.completed\ndata: {\"response\":{\"usage\":{\"input_tokens\":100,\"input_tokens_details\":{\"cached_tokens\":60},\"output_tokens\":30,\"output_tokens_details\":{\"reasoning_tokens\":20}}}}\n\n";
        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from_static(payload))]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel();
        let response = ChatGptClient::aggregate_sse_stream(Box::pin(stream), &sink).await.unwrap();
        let usage = response.usage.unwrap();
        assert_eq!(usage.context_total(), 130);
        assert_eq!(usage.input_tokens, 40);
        assert_eq!(usage.output_tokens, 30);
    }

    #[tokio::test]
    async fn tool_argument_progress_is_reported_as_invisible_activity() {
        let payload = b"event: response.function_call_arguments.delta\ndata: {\"delta\":\"{\\\"a\\\"\"}\n\nevent: response.function_call_arguments.delta\ndata: {\"delta\":\":1}\"}\n\n";
        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from_static(payload))]);
        let (sink, mut rx) = tokio::sync::mpsc::unbounded_channel();
        ChatGptClient::aggregate_sse_stream(Box::pin(stream), &sink).await.unwrap();
        let mut got = Vec::new();
        while let Ok(d) = rx.try_recv() {
            got.push(d);
        }
        assert_eq!(got, vec![crate::StreamDelta::Activity, crate::StreamDelta::Activity]);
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
                assert_eq!(output, &FunctionOutput::Text("{\"ok\":true}".to_string()));
            }
            other => panic!("expected FunctionCallOutput, got {other:?}"),
        }
    }

    fn client(model: &str) -> ChatGptClient {
        ChatGptClient::new(
            "https://chatgpt.com/backend-api/codex".into(),
            model.into(),
            PathBuf::from("/tmp/nonexistent-auth.json"),
        )
    }

    fn reasoning_item() -> serde_json::Value {
        serde_json::json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "enc"})
    }

    fn reasoned_call(model: &str) -> Message {
        let mut call = aisdk::core::tools::ToolCallInfo::new("t");
        call.id("call_1");
        call.input(serde_json::json!({}));
        let extensions = aisdk::extensions::Extensions::default();
        extensions.insert(drift_core::ProviderReplay {
            provider: PROVIDER_ID.into(),
            model: model.into(),
            items: vec![reasoning_item()],
        });
        Message::Assistant(aisdk::core::AssistantMessage::new(
            LanguageModelResponseContentType::ReasonedResponse {
                reasoning: String::new(),
                text: String::new(),
                tool_calls: vec![call],
                extensions,
            },
            None,
        ))
    }

    fn tool_turn(model: &str) -> Messages {
        vec![
            Message::User("go".into()),
            reasoned_call(model),
            Message::Tool(aisdk::core::tools::ToolResultInfo {
                tool: aisdk::core::tools::ToolDetails { name: "t".into(), id: "call_1".into() },
                output: Ok(serde_json::json!("ok")),
                media: vec![],
            }),
        ]
    }

    #[test]
    fn tools_are_sent_in_name_order_whatever_order_they_were_registered_in() {
        let tool = |name: &str| {
            crate::create_aisdk_tool(
                name.to_string(),
                "d".to_string(),
                schemars::schema_for!(serde_json::Value),
                |_| Ok(String::new()),
            )
        };
        let names = |order: &[&str]| -> Vec<String> {
            let list = ToolList::new(order.iter().map(|n| tool(n)).collect());
            let body = serde_json::to_value(client("m").build_request(
                &vec![Message::User("x".into())],
                Some(&list),
                true,
            ))
            .unwrap();
            body["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap().to_string())
                .collect()
        };
        let one = names(&["zeta__b", "file_read", "alpha__a"]);
        assert_eq!(one, vec!["alpha__a", "file_read", "zeta__b"]);
        assert_eq!(one, names(&["alpha__a", "zeta__b", "file_read"]));
    }

    #[test]
    fn requests_ask_for_encrypted_reasoning_so_it_can_be_replayed() {
        let body =
            serde_json::to_value(client("m").build_request(&tool_turn("m"), None, true)).unwrap();
        assert_eq!(body["include"], serde_json::json!(["reasoning.encrypted_content"]));
        assert_eq!(body["store"], false);
    }

    #[test]
    fn stored_reasoning_precedes_its_function_call_without_a_server_id() {
        let body =
            serde_json::to_value(client("m").build_request(&tool_turn("m"), None, true)).unwrap();
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[1]["type"], "reasoning");
        assert_eq!(input[1]["encrypted_content"], "enc");
        assert!(input[1].get("id").is_none(), "store:false has nothing to point an id at");
        assert_eq!(input[2]["type"], "function_call");
        assert_eq!(input[3]["type"], "function_call_output");
    }

    #[test]
    fn reasoning_produced_by_another_model_is_not_sent() {
        let request = client("m2").build_request(&tool_turn("m"), None, true);
        assert!(!request.replays_reasoning());
    }

    #[test]
    fn replay_can_be_turned_off_for_the_recovery_call() {
        let request = client("m").build_request_with(&tool_turn("m"), None, true, false);
        assert!(!request.replays_reasoning());
        assert_eq!(request.input.len(), 3, "user, function_call, output");
    }

    #[test]
    fn tool_result_images_are_sent_with_the_result() {
        let mut messages = tool_turn("m");
        if let Some(Message::Tool(t)) = messages.last_mut() {
            t.media = vec![aisdk::core::messages::MediaContent::new("QUJD", "image/png")];
        }
        let body = serde_json::to_value(client("m").build_request(&messages, None, true)).unwrap();
        let output = &body["input"][3]["output"];
        assert_eq!(output[0]["type"], "input_text");
        assert_eq!(output[1]["type"], "input_image");
        assert_eq!(output[1]["image_url"], "data:image/png;base64,QUJD");
    }

    #[test]
    fn a_result_without_images_stays_a_plain_string() {
        let body =
            serde_json::to_value(client("m").build_request(&tool_turn("m"), None, true)).unwrap();
        assert!(body["input"][3]["output"].is_string());
    }

    #[tokio::test]
    async fn session_effort_is_request_scoped_and_default_is_preserved() {
        let client = client("m").with_reasoning_effort(Some("low".into()));
        let messages = Messages::new();
        let effort = crate::with_reasoning_effort(Some("high".into()), async {
            client.build_request(&messages, None, false).reasoning.unwrap().effort
        })
        .await;
        assert_eq!(effort, "high");
        assert_eq!(client.build_request(&messages, None, false).reasoning.unwrap().effort, "low");
    }

    #[test]
    fn reasoning_effort_is_sent_only_when_configured() {
        let none =
            serde_json::to_value(client("m").build_request(&tool_turn("m"), None, true)).unwrap();
        assert!(none.get("reasoning").is_none());
        let low = client("m").with_reasoning_effort(Some("low".into()));
        let body = serde_json::to_value(low.build_request(&tool_turn("m"), None, true)).unwrap();
        assert_eq!(body["reasoning"], serde_json::json!({"effort": "low"}));
    }

    #[test]
    fn the_cache_key_is_stable_across_a_growing_conversation_and_differs_between_conversations() {
        let c = client("m");
        let key = |m: &Messages| c.build_request(m, None, true).prompt_cache_key;
        let short = vec![Message::User("task A".into())];
        let mut long = short.clone();
        long.push(Message::Assistant("working".to_string().into()));
        long.push(Message::User("more".into()));
        assert!(key(&short).is_some());
        assert_eq!(key(&short), key(&long));
        assert_ne!(key(&short), key(&vec![Message::User("task B".into())]));
        assert_eq!(key(&Vec::new()), None);
    }

    #[test]
    fn only_a_finished_reasoning_item_with_encrypted_state_is_captured() {
        let done = |item: serde_json::Value| {
            serde_json::json!({"type": "response.output_item.done", "item": item}).to_string()
        };
        assert_eq!(completed_reasoning_item(&done(reasoning_item())), Some(reasoning_item()));
        let plain = serde_json::json!({"type": "reasoning", "encrypted_content": ""});
        assert_eq!(completed_reasoning_item(&done(plain)), None);
        let call = serde_json::json!({"type": "function_call", "encrypted_content": "x"});
        assert_eq!(completed_reasoning_item(&done(call)), None);
        assert_eq!(completed_reasoning_item("not json"), None);
    }

    #[tokio::test]
    async fn streamed_reasoning_items_come_back_on_the_response() {
        let payload = format!(
            "event: response.output_item.done\ndata: {}\n\n",
            serde_json::json!({"item": reasoning_item()})
        );
        let stream = futures::stream::iter(vec![Ok(bytes::Bytes::from(payload))]);
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel();
        let response = ChatGptClient::aggregate_sse_stream(Box::pin(stream), &sink).await.unwrap();
        let replay = response.provider_replay.expect("reasoning captured");
        assert_eq!(replay.provider, PROVIDER_ID);
        assert_eq!(replay.items, vec![reasoning_item()]);
    }
}
