//! Drift Provider - aisdk.rs Integration Layer
//!
//! A comprehensive integration layer for aisdk.rs supporting 70+ LLM providers.
//! Provides DriftProvider, DriftProviderConfig, and ProviderRegistry for
//! seamless AI agent integration.

use aisdk::core::DynamicModel;
use aisdk::core::LanguageModel;
use aisdk::core::language_model::LanguageModelStreamChunkType;
use aisdk::core::messages::Messages;
use aisdk::core::tools::{ToolExecute, ToolList};
use aisdk::error::Error as AiSdkError;
use aisdk::providers::ToolCallExtraContent;
use aisdk::providers::anthropic::Anthropic;
use aisdk::providers::deepseek::Deepseek;
use aisdk::providers::llama::Llama;
use aisdk::providers::openai::OpenAI;
use aisdk::providers::openai_compatible::OpenAICompatible;
use anthropic_compat::AnthropicCompatClient;
use anthropic_native::AnthropicNativeClient;
use chatgpt::ChatGptClient;
use futures::Stream;
use futures::StreamExt;
use serde::{Deserialize, Serialize};

pub mod aliyun;
mod anthropic_compat;
mod anthropic_native;
mod chatgpt;
mod thinking;
pub use thinking::ThinkingControl;
pub mod chatgpt_auth;
mod claude_code;
mod concurrency_lock;
pub mod rate_limiter;
pub mod retry;
pub mod usage;
pub use rate_limiter::{RateLimitError, RateLimiter};
pub use retry::{RetryConfig, with_retry};
use std::collections::HashMap;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Mutex;

// ============================================================================
// Section: Error Types
// ============================================================================

/// Errors that can occur when working with DriftProvider.
#[derive(Error, Debug)]
pub enum DriftProviderError {
    /// Provider initialization failed.
    #[error("Provider initialization failed: {0}")]
    InitializationError(String),

    /// No generation progress. Retrying a partial answer could duplicate output or tools.
    #[error(
        "{model} produced no streaming progress for {seconds} seconds. Please retry or select another model."
    )]
    StreamIdle { model: String, seconds: u64 },

    /// Provider type is not supported.
    #[error("Provider type '{0}' is not supported")]
    UnsupportedProviderType(String),

    /// Provider was not found in the registry.
    #[error("Provider '{0}' not found in registry")]
    ProviderNotFound(String),

    /// Invalid configuration provided.
    #[error("Invalid configuration: {0}")]
    InvalidConfig(String),

    /// Missing required configuration field.
    #[error("Missing required configuration field: {0}")]
    MissingConfigField(String),

    /// AI SDK error wrapper.
    #[error("AI SDK error: {0}")]
    AiSdkError(#[from] AiSdkError),

    /// Serialization/deserialization error.
    #[error("Serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),

    /// The response hit the output token limit and left nothing safe to use:
    /// either no visible output (the budget went to thinking), or a tool call
    /// that was cut off, whose arguments are incomplete and must not run.
    #[error("the model reached its max_tokens output limit before finishing: {detail}")]
    MaxTokensNoOutput { detail: String, usage: Option<TokenUsage>, model: Option<String> },

    /// An explicit provider refusal, possibly with billable usage. Never retry it.
    #[error(
        "Provider refused to generate a response (stop_reason=refusal). Review your prompt or conversation."
    )]
    ProviderRefusal { usage: Option<TokenUsage>, model: Option<String> },
}

impl DriftProviderError {
    fn with_refusal_model(mut self, model_name: &str) -> Self {
        if let Self::ProviderRefusal { model, .. } | Self::MaxTokensNoOutput { model, .. } =
            &mut self
        {
            *model = Some(model_name.to_owned());
        }
        self
    }
}

/// Rejects a response that ended with `stop_reason: max_tokens` and holds
/// nothing safe to act on. Text without tool calls is an ordinary truncated
/// reply and is kept. With tool calls the last one may be incomplete, and
/// which one was cut is not reported, so none of them may run.
pub(crate) fn check_max_tokens(
    stop_reason: Option<&str>,
    text: &str,
    tool_calls: &[ToolCall],
    usage: &Option<TokenUsage>,
) -> DriftProviderResult<()> {
    if stop_reason != Some("max_tokens") {
        return Ok(());
    }
    let detail = match tool_calls.last() {
        Some(call) => format!("a `{}` tool call was cut off", call.name),
        None if text.trim().is_empty() => "it produced no visible output".to_string(),
        None => {
            tracing::warn!(text_chars = text.len(), "response truncated at max_tokens");
            return Ok(());
        }
    };
    tracing::warn!(
        output_tokens = usage.as_ref().map(|u| u.output_tokens),
        detail,
        "response unusable: max_tokens reached"
    );
    Err(DriftProviderError::MaxTokensNoOutput { detail, usage: usage.clone(), model: None })
}

/// Result type for DriftProvider operations.
pub type DriftProviderResult<T> = Result<T, DriftProviderError>;

/// Phrases (lowercased) that distinguish a context-length / payload-too-large
/// rejection from other 4xx errors. Extend as new providers surface new wording.
const CONTEXT_OVERFLOW_PHRASES: &[&str] = &[
    "context length",
    "context_length_exceeded",
    "maximum context",
    "context window",
    "too many tokens",
    "prompt is too long",
    "reduce the length",
    "string too long",
    "maximum size",
    "request_too_large",
    "exceeds the maximum",
];

/// Extracts the HTTP status code carried by a provider error. `Some` only for
/// failures backed by an actual HTTP response (aisdk `ApiError` and the
/// anthropic-compatible client's structured rejection); transport, config,
/// and in-stream event errors have no status and yield `None`.
pub fn http_status(err: &DriftProviderError) -> Option<reqwest::StatusCode> {
    match err {
        DriftProviderError::AiSdkError(AiSdkError::ApiError { status_code, .. }) => *status_code,
        _ => None,
    }
}

/// Returns true when `err` is an HTTP 429 (rate limited / overloaded)
/// rejection, judged strictly by the response status code — never by the
/// error-body text.
pub fn is_rate_limited(err: &DriftProviderError) -> bool {
    http_status(err) == Some(reqwest::StatusCode::TOO_MANY_REQUESTS)
}

/// Whether a failed request should be asked again of the fallback model: the provider said it has
/// no capacity for it (429, 408, any 5xx). A request it rejected as wrong (400, 401, 403, 404, 422)
/// would fail the same way, and retrying it elsewhere could hide a broken credential.
pub fn should_fall_back(err: &DriftProviderError) -> bool {
    http_status(err).is_some_and(|status| {
        status == reqwest::StatusCode::TOO_MANY_REQUESTS
            || status == reqwest::StatusCode::REQUEST_TIMEOUT
            || status.is_server_error()
    })
}

/// [`should_fall_back`], and the client has not already been shown part of the failed answer: a
/// second model's answer would be appended to the first's words.
fn may_fall_back(err: &DriftProviderError, already_streamed: bool) -> bool {
    !already_streamed && should_fall_back(err)
}

/// Returns true when `err` looks like a *transient* provider failure worth
/// retrying as-is: the same request, unchanged, has a real chance of
/// succeeding on a second attempt.
///
/// Judged strictly by HTTP status, never by message text, EXCEPT for one
/// deliberately narrow case ([`is_body_read_failure`]) where no status
/// exists to judge in the first place:
///
/// - `502`/`503`/`504` — gateway/overload rejections, retryable by
///   definition.
/// - `408` — the provider timed out reading the request.
/// - `409` — a transient conflict (e.g. a concurrent-request limit).
/// - `400` **only when it interrupted an in-flight stream** — an SSE
///   endpoint that accepted the request and then failed mid-stream with a
///   bodyless 400 (observed from DeepSeek) is reporting an internal
///   hiccup, not a malformed request: a genuinely invalid request is
///   rejected before any stream is established. A plain (non-streaming)
///   400 stays permanent, since that *is* the malformed-request signal.
/// - **no status at all**, when the failure happened while reading/decoding
///   the HTTP response body itself (see [`is_body_read_failure`]) -- a
///   transport-level hiccup (dropped/truncated connection, corrupted
///   chunked encoding) mid-response, not a rejection the provider ever
///   actually sent. aisdk's own `retry_request` (`core/client.rs`) already
///   retries connection/timeout failures that occur before a response
///   starts arriving, but a body-read failure happens strictly after that
///   point (`resp.text().await` failing on an already-established
///   response), so it falls through aisdk's own retry entirely and needs
///   to be retried here instead. Observed in practice against DeepSeek
///   during a long delegation turn, surfacing as `API error: None - Failed
///   to read response: error decoding response body` and killing the
///   whole delegation on a one-off network blip.
/// - **no status at all**, when the failure is `reqwest_eventsource`'s own
///   `StreamEnded` ("the SSE connection closed before a terminal event
///   arrived") -- see [`is_stream_ended_without_terminal_event`] -- another
///   connection-level hiccup with no HTTP response to carry a status on,
///   same category as a body-read failure.
///
/// `429` is deliberately excluded: it has its own dedicated backoff path
/// (`is_rate_limited` + the opt-in `{429}` nudge), which retries with a
/// delay rather than immediately.
pub fn is_transient(err: &DriftProviderError) -> bool {
    let Some(status) = http_status(err) else {
        return is_body_read_failure(err) || is_stream_ended_without_terminal_event(err);
    };
    if matches!(
        status,
        reqwest::StatusCode::REQUEST_TIMEOUT
            | reqwest::StatusCode::CONFLICT
            | reqwest::StatusCode::BAD_GATEWAY
            | reqwest::StatusCode::SERVICE_UNAVAILABLE
            | reqwest::StatusCode::GATEWAY_TIMEOUT
    ) {
        return true;
    }
    // A mid-stream 400 (see doc above). `drain_stream` is the only place
    // that tags a failure this way, so the marker is unambiguous.
    status == reqwest::StatusCode::BAD_REQUEST && err.to_string().contains("streaming failed:")
}

/// Returns true when `err` is an aisdk `ApiError` with no HTTP status at
/// all, whose message is the specific "Failed to read response: ..." shape
/// `retry_request` (aisdk `core/client.rs`) produces when `resp.text().await`
/// itself fails on an already-established response -- i.e. a transport
/// error that happened strictly *after* a status line was received, not
/// before (a pre-response connect/timeout failure has its own, already-
/// retried path inside aisdk and never reaches drift as an `ApiError` at
/// all). Matched on the literal prefix aisdk always uses for this specific
/// failure, not on the broader "no status code" shape alone -- an `ApiError`
/// with `status_code: None` and some OTHER message is a genuinely different,
/// not-known-to-be-transient failure this must not silently swallow into an
/// infinite-looking retry loop.
fn is_body_read_failure(err: &DriftProviderError) -> bool {
    matches!(
        err,
        DriftProviderError::AiSdkError(AiSdkError::ApiError { status_code: None, details })
            if details.starts_with("Failed to read response:")
    )
}

/// Returns true when `err` is a mid-stream failure whose underlying cause
/// was `reqwest_eventsource::Error::StreamEnded` -- the SSE connection
/// closed (the server dropped it, a proxy reset it, a load balancer
/// recycled the connection, ...) before a terminal event (`[DONE]`, a
/// `response.completed` event, or an explicit error event) ever arrived.
/// This has no HTTP status of its own (it's a transport-level observation,
/// not a rejection the provider sent), so it reaches drift as a `status_code:
/// None` failure -- `drain_stream` wraps any no-status stream failure as
/// `DriftProviderError::InitializationError`, not `AiSdkError::ApiError`,
/// so this can't be folded into [`is_body_read_failure`]'s pattern despite
/// being the same category of hiccup: a stream that was progressing
/// normally got cut off by the transport, not something the request itself
/// did wrong. Retrying the same request has a real chance of succeeding,
/// exactly like a body-read failure.
///
/// Matched on the literal message `reqwest_eventsource::Error::StreamEnded`
/// renders as (`"Stream ended"`), wrapped in the `"streaming failed: ..."`
/// prefix `drain_stream` always adds and the `"API error: None - ..."`
/// prefix aisdk's `Error::ApiError`/`LanguageModelStreamChunkType::Failed`
/// always render with -- not on the broader "no status, InitializationError"
/// shape alone, since that variant also covers genuinely non-transient
/// provider config failures (see its other construction sites).
fn is_stream_ended_without_terminal_event(err: &DriftProviderError) -> bool {
    matches!(
        err,
        DriftProviderError::InitializationError(msg)
            if msg.contains("streaming failed:") && msg.ends_with("Stream ended")
    )
}

/// Returns true when `err` represents a provider rejection caused by the
/// request being too large for the provider to accept -- either the
/// request's total byte size (HTTP 413, e.g. Anthropic's
/// `request_too_large`) or its token count (typically HTTP 400 with a
/// context-length phrase, e.g. OpenAI's `context_length_exceeded`).
/// Compaction (shrinking the conversation history and retrying) is a
/// reasonable recovery for both: an oversized byte payload is most often
/// caused by the same accumulated history that also drives up token count,
/// even though the provider's stated reason differs.
///
/// A 413 is treated as unambiguous on the status code alone -- unlike 400,
/// which providers use for many unrelated client errors (bad API key,
/// malformed JSON, invalid parameters), a 413 by definition means "this
/// request is too large", so no phrase match is required. A 400 still
/// requires one of `CONTEXT_OVERFLOW_PHRASES` to avoid misclassifying an
/// unrelated 400 as recoverable via compaction.
pub fn is_context_overflow(err: &DriftProviderError) -> bool {
    if http_status(err) == Some(reqwest::StatusCode::PAYLOAD_TOO_LARGE) {
        return true;
    }
    let text = err.to_string().to_lowercase();
    let has_status = text.contains("400")
        || text.contains("413")
        || text.contains("bad request")
        || text.contains("payload too large");
    let has_phrase = CONTEXT_OVERFLOW_PHRASES.iter().any(|p| text.contains(p));
    has_status && has_phrase
}

// ============================================================================
// Section: Tool Call Types
// ============================================================================

/// Represents a tool call request from the LLM.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    /// The name of the tool to call.
    pub name: String,
    /// The arguments to pass to the tool.
    pub arguments: serde_json::Value,
    /// Unique identifier for this tool call.
    pub id: Option<String>,
}

/// Represents a tool call result after execution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    /// The name of the tool that was called.
    pub name: String,
    /// The result of the tool execution.
    pub content: serde_json::Value,
    /// Whether the tool call was successful.
    pub is_error: bool,
    /// Unique identifier matching the original tool call.
    pub id: Option<String>,
}

/// Response from generate_with_tools containing text and/or tool calls.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GenerateResponse {
    /// Text content from the LLM.
    pub text: String,
    /// Tool calls requested by the LLM.
    pub tool_calls: Vec<ToolCall>,
    /// Results of tools the provider executed during this turn, in call order.
    /// Empty when the provider does not execute tools itself (e.g. the raw
    /// Anthropic-compatible client) or when the LLM requested no tools.
    pub tool_results: Vec<ToolResult>,
    /// Whether the LLM has finished (no more tool calls expected).
    pub is_finished: bool,
    /// The provider reported that `text` was cut off at the output token
    /// limit. Only the Anthropic clients report it.
    #[serde(default)]
    pub truncated: bool,
    /// Reasoning content from thinking models (DeepSeek R1, OpenAI o1).
    /// Must be echoed back in subsequent requests.
    pub reasoning_content: Option<String>,
    /// Token usage for this turn, when the provider reports it. `None` for
    /// providers/paths that expose no usage (e.g. the aisdk streaming path).
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    /// The model that actually generated this response. Set by the native
    /// Anthropic client to distinguish warmup (Haiku) from primary (Sonnet).
    #[serde(default)]
    pub model_used: Option<String>,
    /// Opaque provider reasoning state (for example encrypted Responses reasoning items) that
    /// must accompany this turn's tool calls when they are sent back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_replay: Option<drift_core::ProviderReplay>,
}

/// Per-turn token usage. `total()` is defined as cache_read + cache_creation +
/// output (the billable "new" work plus cached reads), matching the Anthropic
/// usage model. `input_tokens` is reported for completeness but is NOT part of
/// `total()`.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_creation_tokens: u64,
}

impl TokenUsage {
    /// Billable total for the turn: cache_read + cache_creation + output.
    pub fn total(&self) -> u64 {
        self.cache_read_tokens + self.cache_creation_tokens + self.output_tokens
    }

    /// Total tokens occupying the context window:
    /// input + cache_read + cache_creation + output.
    /// `input_tokens` covers non-cached input (user/assistant messages);
    /// `cache_read` covers tokens served from cache; `cache_creation` covers
    /// content newly written to cache (system prompt, tool docs) — all three
    /// consume context window space.
    pub fn context_total(&self) -> u64 {
        self.input_tokens + self.cache_read_tokens + self.cache_creation_tokens + self.output_tokens
    }
}

/// Builds a [`TokenUsage`] from aisdk's generic [`aisdk::core::language_model::Usage`].
///
/// aisdk's `Usage.input_tokens` means different things depending on the
/// upstream API shape, and the generic struct doesn't carry that
/// distinction:
/// - Anthropic's native Messages API reports `input_tokens` as the
///   *non-cached* portion of the prompt — cache_read/cache_creation are
///   separate, additive counters (verified against the wire format;
///   `aisdk::providers::anthropic`'s conversion mirrors this exactly).
/// - Every OpenAI-shaped API (OpenAI's own Responses/Chat Completions API,
///   and every `openai_chat_completions`-based provider: Deepseek, Llama,
///   OpenAICompatible) reports `input_tokens`/`prompt_tokens` as the
///   *total* prompt size, with `cached_tokens` a **subset** of it — not
///   additional tokens on top. Treating it as additive (as a naive
///   passthrough of aisdk's `Usage` does) double-counts the cached portion:
///   a fully cached 20K-token prompt would report `input: 20K, cache_new:
///   20K` instead of `input: 0, cache_read: 20K`.
///
/// `input_includes_cached` selects which semantics apply; pass `true` for
/// every provider except Anthropic. `cache_miss_tokens` (chat-completions'
/// name for "prompt tokens not served from cache") is not used as
/// cache-creation: chat-completions APIs don't report a distinct
/// cache-write cost, and cache_miss_tokens is already implied by
/// `input_tokens - cached_tokens`.
fn token_usage_from_aisdk(
    usage: &aisdk::core::language_model::Usage,
    input_includes_cached: bool,
) -> TokenUsage {
    let cache_read = usage.cached_tokens.unwrap_or(0) as u64;
    let raw_input = usage.input_tokens.unwrap_or(0) as u64;
    let input_tokens =
        if input_includes_cached { raw_input.saturating_sub(cache_read) } else { raw_input };
    TokenUsage {
        input_tokens,
        output_tokens: usage.output_tokens.unwrap_or(0) as u64,
        cache_read_tokens: cache_read,
        // Only Anthropic's native usage carries a genuine cache-creation
        // (cache-write) cost as a separate field; aisdk's generic Usage
        // folds Anthropic's cache_creation_input_tokens into cached_tokens
        // (see aisdk::providers::anthropic::conversions), so there is no
        // separate signal left to recover it from here. OpenAI-shaped APIs
        // never report a cache-write cost at all.
        cache_creation_tokens: 0,
    }
}

/// An incremental piece of model output produced while streaming.
/// ACP-agnostic: the ACP server maps `Text` to `AgentMessageChunk` and
/// `Reasoning` to `AgentThoughtChunk`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDelta {
    /// A chunk of assistant-visible answer text.
    Text(String),
    /// A chunk of model reasoning / thinking.
    Reasoning(String),
    /// Provider made progress without user-visible text (for example tool arguments).
    Activity,
}

/// Common wrapper for creating aisdk Tool from execute function and metadata.
pub fn create_aisdk_tool(
    name: String,
    description: String,
    input_schema: schemars::Schema,
    execute_fn: impl Fn(serde_json::Value) -> Result<String, String> + Send + Sync + 'static,
) -> aisdk::core::tools::Tool {
    aisdk::core::tools::Tool {
        name,
        description,
        input_schema,
        execute: ToolExecute::from_sync(move |_ctx, input| {
            execute_fn(input).map_err(aisdk::error::Error::ToolCallError)
        }),
    }
}

/// Converts a drift-tools Tool to an aisdk Tool.
pub fn drift_tool_to_aisdk_tool<T: drift_tools::Tool + 'static>(
    drift_tool: T,
    ctx: drift_core::SessionContext,
) -> aisdk::core::tools::Tool {
    let name = drift_tool.name().to_string();
    let description = drift_tool.description().to_string();
    // `schema_with_timeout`, not `parameters_schema` directly: every tool
    // advertises the generic `timeout_secs` override to the model, not just
    // the ones (currently only `shell_exec`) that declare it themselves.
    let input_schema = drift_tool.schema_with_timeout();

    create_aisdk_tool(name, description, input_schema, move |input| {
        drift_tool.execute(&input, &ctx).map(|v| v.to_string()).map_err(|e| e.to_string())
    })
}

/// Creates a ToolList from drift-tools ToolRegistry.
///
/// `bypass` must reflect the *session's* actually-effective permission mode
/// (`PermissionMode::skips_permission_checks()`), not just the server-wide
/// configured default -- this is the pass aisdk itself makes inline (before
/// the caller's own gap-resolution loop ever sees the call), so a session
/// switched to `bypass` via `session/set_mode` genuinely skips checks here
/// too, rather than still being denied by the registry's static,
/// process-startup-time policy. See `AcpServer::build_llm_tool_list`'s call
/// site for how the flag is derived.
pub fn create_tool_list_from_registry(
    registry: &std::sync::Arc<drift_tools::ToolRegistry>,
    ctx: drift_core::SessionContext,
    bypass: bool,
) -> ToolList {
    create_filtered_tool_list_from_registry(registry, None, ctx, bypass)
}

/// Creates a ToolList from drift-tools ToolRegistry with optional name filtering.
/// If filter is None, all tools are included. If filter is Some, only tools with names in the filter are included.
///
/// See [`create_tool_list_from_registry`]'s doc for what `bypass` means and
/// why it must be session-derived rather than the registry's own static
/// policy.
pub fn create_filtered_tool_list_from_registry(
    registry: &std::sync::Arc<drift_tools::ToolRegistry>,
    filter: Option<&[String]>,
    ctx: drift_core::SessionContext,
    bypass: bool,
) -> ToolList {
    create_cancellable_tool_list_from_registry(registry, filter, ctx, bypass, false)
}

/// Like [`create_filtered_tool_list_from_registry`]; with `cancellable` the tools stop when the turn
/// using the list is cancelled. aisdk runs these tools inline on the generation's own thread, so they
/// are moved to the blocking pool and the turn awaits them; dropping the turn raises the flag that
/// a long-running tool such as `shell_exec` polls through [`drift_tools::cancel`].
pub fn create_cancellable_tool_list_from_registry(
    registry: &std::sync::Arc<drift_tools::ToolRegistry>,
    filter: Option<&[String]>,
    ctx: drift_core::SessionContext,
    bypass: bool,
    cancellable: bool,
) -> ToolList {
    let mut tools = Vec::new();
    for tool_name in registry.list() {
        if filter.is_some_and(|names| !names.contains(&tool_name)) {
            continue;
        }
        let Some(tool) = registry.get(&tool_name) else { continue };
        let name = tool.name().to_string();
        let description = tool.description().to_string();
        // `schema_with_timeout`, not `parameters_schema` directly: every tool
        // advertises the generic `timeout_secs` override to the model, not just
        // the ones (currently only `shell_exec`) that declare it themselves.
        let input_schema = tool.schema_with_timeout();

        let run = {
            let tool_name = tool_name.clone();
            let registry = std::sync::Arc::clone(registry);
            let ctx = ctx.clone();
            move |input: serde_json::Value| {
                run_registry_tool(&registry, &tool_name, &input, &ctx, bypass)
            }
        };
        // A call that asks for a background run is not run here: aisdk executes registry tools
        // while it generates, and the command would then run a second time as the task the turn
        // loop starts for it. It gets a placeholder answer, which the loop discards.
        let tool_for_defer = tool_name.clone();
        let execute = if cancellable {
            let run = std::sync::Arc::new(run);
            ToolExecute::from_async(move |_ctx, input| {
                let run = std::sync::Arc::clone(&run);
                let deferred = drift_tools::background::wants_background(&tool_for_defer, &input);
                async move {
                    if deferred {
                        return Ok(drift_tools::background::DEFERRED_NOTE.to_string());
                    }
                    run_cancellable(run, input).await
                }
            })
        } else {
            ToolExecute::from_sync(move |_ctx, input| {
                if drift_tools::background::wants_background(&tool_for_defer, &input) {
                    return Ok(drift_tools::background::DEFERRED_NOTE.to_string());
                }
                run(input).map_err(aisdk::error::Error::ToolCallError)
            })
        };
        tools.push(aisdk::core::tools::Tool { name, description, input_schema, execute });
    }
    ToolList::new(tools)
}

/// Runs one registry tool with the session's permission check.
///
/// `bypass`: enforce against an explicit allow-everything set instead of falling through to the
/// registry's own static policy (`execute_checked`'s `None` path), so a session whose *effective*
/// mode is `bypass` -- even if that differs from the server-wide default the registry was built
/// with -- genuinely skips every check here, matching what
/// `PermissionMode::skips_permission_checks` promises.
fn run_registry_tool(
    registry: &drift_tools::ToolRegistry,
    tool_name: &str,
    input: &serde_json::Value,
    ctx: &drift_core::SessionContext,
    bypass: bool,
) -> Result<String, String> {
    if registry.get(tool_name).is_none() {
        return Err(format!("Tool not found: {}", tool_name));
    }
    let check_set =
        bypass.then(|| drift_core::permissions::PermissionSet::from_allowed_patterns(["*"]));
    registry
        .execute_checked_with(tool_name, input, check_set.as_ref(), ctx)
        .map(|v| v.to_string())
        .map_err(|e| e.to_string())
}

/// Runs a blocking tool on the blocking pool and awaits it, instead of blocking the thread polling
/// the turn. The turn can then be dropped (cancelled) while the tool runs; dropping this future
/// raises the flag the tool polls through [`drift_tools::cancel`], and the tool stops.
async fn run_cancellable<F>(
    run: std::sync::Arc<F>,
    input: serde_json::Value,
) -> Result<String, aisdk::error::Error>
where
    F: Fn(serde_json::Value) -> Result<String, String> + Send + Sync + 'static,
{
    struct RaiseOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for RaiseOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    let abandoned = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _raise = RaiseOnDrop(abandoned.clone());
    let joined = tokio::task::spawn_blocking(move || {
        let _scope = drift_tools::cancel::enter(abandoned);
        run(input)
    })
    .await;
    match joined {
        Ok(result) => result.map_err(aisdk::error::Error::ToolCallError),
        Err(e) => Err(aisdk::error::Error::ToolCallError(format!("tool task failed: {e}"))),
    }
}

/// Builds an aisdk Tool that invokes an MCP tool through the given client.
///
/// The MCP tool is namespaced (`server__tool`) and executed asynchronously via
/// [`ToolExecute::from_async`], so no blocking is needed. A malformed MCP input
/// schema falls back to an empty object schema rather than dropping the tool.
pub fn create_mcp_aisdk_tool(
    info: drift_tools::McpToolInfo,
    mcp_client: Arc<dyn drift_tools::McpClientProvider + Send + Sync>,
) -> aisdk::core::tools::Tool {
    let name = info.name;
    let description = info.description.unwrap_or_default();
    let input_schema: schemars::Schema = serde_json::from_value(info.input_schema)
        .unwrap_or_else(|_| serde_json::from_value(serde_json::json!({"type": "object"})).unwrap());
    // MCP calls go through the same `timeout_secs`-reading outer wrapper
    // (`AcpServer::effective_tool_timeout`) as registry tools despite living
    // outside `ToolRegistry`, so they get the same generic override
    // advertised in their schema.
    let input_schema = drift_tools::inject_generic_timeout_secs(input_schema);

    let tool_name = name.clone();
    aisdk::core::tools::Tool {
        name,
        description,
        input_schema,
        execute: ToolExecute::from_async(move |_ctx, input| {
            let mcp_client = Arc::clone(&mcp_client);
            let tool_name = tool_name.clone();
            async move {
                mcp_client
                    .execute_tool(&tool_name, input)
                    .await
                    .map(|v| v.to_string())
                    .map_err(|e| AiSdkError::ToolCallError(e.to_string()))
            }
        }),
    }
}

/// Builds an aisdk Tool that invokes a client-side ACP tool through the
/// given [`drift_tools::ClientToolInvoker`], mirroring
/// [`create_mcp_aisdk_tool`]'s role for MCP tools. `wire_method` is the ACP
/// method actually sent (`fs/read_text_file`, `terminal/create`, or a
/// `_`-prefixed extension method); `tool_name` is the model-facing name.
/// Providers that pre-execute tools inline run the real client round-trip
/// through this execute; providers that return unexecuted tool calls are
/// instead routed by the tool-calling loop, which recognizes client-tool
/// names on a registry miss.
pub fn create_client_aisdk_tool(
    tool_name: String,
    description: String,
    input_schema: schemars::Schema,
    wire_method: String,
    invoker: Arc<dyn drift_tools::ClientToolInvoker>,
) -> aisdk::core::tools::Tool {
    aisdk::core::tools::Tool {
        name: tool_name,
        description,
        input_schema,
        execute: ToolExecute::from_async(move |_ctx, input| {
            let invoker = Arc::clone(&invoker);
            let wire_method = wire_method.clone();
            async move {
                invoker
                    .invoke(&wire_method, input)
                    .await
                    .map(|v| v.to_string())
                    .map_err(AiSdkError::ToolCallError)
            }
        }),
    }
}

// Request-scoped reasoning effort. Scope the future rather than mutating the
// shared provider, so cancellation, fallback and concurrent sessions cannot
// leave another session's settings installed.
tokio::task_local! {
    static SESSION_REASONING_EFFORT: Option<String>;
}

pub async fn with_reasoning_effort<T>(
    effort: Option<String>,
    request: impl std::future::Future<Output = T>,
) -> T {
    SESSION_REASONING_EFFORT.scope(effort, request).await
}

pub(crate) fn session_reasoning_effort() -> Option<String> {
    SESSION_REASONING_EFFORT.try_with(Clone::clone).ok().flatten()
}

// ============================================================================
// Section: TextGenerator Trait
// ============================================================================

/// Abstract trait for text generation with tool support.
/// Enables mocking LLM responses in tests.
#[async_trait::async_trait]
pub trait TextGenerator: Send + Sync {
    /// Generate text without tool support, returning both text and tool calls.
    /// This method does not add any tools to the request and does not use stop_when.
    async fn generate_text(&mut self, messages: Messages) -> DriftProviderResult<GenerateResponse>;

    /// Generate text with optional tool support, returning both text and tool calls.
    async fn generate_text_with_tools(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
    ) -> DriftProviderResult<GenerateResponse>;

    /// Generate text with tool support while streaming incremental output to
    /// `sink`. Returns the same aggregated `GenerateResponse` as
    /// `generate_text_with_tools`. The default impl is non-streaming: it calls
    /// `generate_text_with_tools` and emits the whole reply as one `Text`
    /// delta, so providers without real streaming (e.g. `MockProvider`) keep
    /// working unchanged.
    async fn generate_text_with_tools_streaming(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
        sink: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        let response = self.generate_text_with_tools(messages, tools).await?;
        if !response.text.is_empty() {
            let _ = sink.send(StreamDelta::Text(response.text.clone()));
        }
        Ok(response)
    }

    /// Sets tool documentation for providers that support separate cached
    /// system blocks (e.g. Anthropic native). Default is a no-op.
    fn set_tool_documentation(&mut self, _docs: String) {}

    /// Replaces the underlying provider when this generator is a
    /// hot-swappable wrapper ([`HotSwapProvider`]); all other implementors
    /// return an error. Used by ACP `_cc.leafai/provider/set` to switch providers at
    /// runtime without restarting the process. Default: not swappable.
    fn swap(&self, _next: SharedProvider) -> DriftProviderResult<()> {
        Err(DriftProviderError::InvalidConfig("provider is not hot-swappable".into()))
    }

    /// An independent copy of this generator that can run a generation without
    /// the caller holding the mutex around `self`.
    ///
    /// The generate methods take `&mut self`, so everyone sharing a
    /// [`SharedProvider`] must hold its mutex for the whole network round-trip,
    /// and concurrent sessions queue behind each other. A provider that is a
    /// self-contained value (no state that has to be shared between calls)
    /// returns a copy here, and [`acquire_generator`] then releases the lock
    /// before generating. The default, `None`, keeps the old behaviour: calls
    /// are serialized behind the mutex.
    async fn snapshot(&self) -> Option<Box<dyn TextGenerator>> {
        None
    }
}

/// A shared, mutex-guarded provider handle — the shape `ServerState.provider`
/// and every turn's call site already use.
pub type SharedProvider = Arc<Mutex<dyn TextGenerator>>;

/// A generator ready to run one generation, obtained from [`acquire_generator`].
/// Use it like a `&mut dyn TextGenerator`.
pub enum GenerationHandle {
    /// An independent copy of the provider. No lock is held while it generates,
    /// so other sessions are free to generate at the same time.
    Detached(Box<dyn TextGenerator>),
    /// The provider cannot be copied, so its mutex stays locked until this
    /// handle is dropped: generations through it are serialized.
    Shared(tokio::sync::OwnedMutexGuard<dyn TextGenerator>),
}

impl std::ops::Deref for GenerationHandle {
    type Target = dyn TextGenerator;

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Detached(generator) => generator.as_ref(),
            Self::Shared(guard) => &**guard,
        }
    }
}

impl std::ops::DerefMut for GenerationHandle {
    fn deref_mut(&mut self) -> &mut Self::Target {
        match self {
            Self::Detached(generator) => generator.as_mut(),
            Self::Shared(guard) => &mut **guard,
        }
    }
}

/// Gets a generator to run one generation on `provider`, holding the shared
/// mutex only as long as that takes.
///
/// When the provider supports [`TextGenerator::snapshot`] the mutex is released
/// immediately and the returned handle owns a private copy, so many sessions
/// can be generating at once. Otherwise the handle keeps the mutex locked until
/// it is dropped, exactly as locking it directly would.
///
/// Call this instead of `provider.lock().await` around a generation; locking
/// the mutex across the call is what makes sessions wait for each other.
pub async fn acquire_generator(provider: &SharedProvider) -> GenerationHandle {
    let guard = Arc::clone(provider).lock_owned().await;
    let detached = guard.snapshot().await;
    match detached {
        Some(generator) => GenerationHandle::Detached(generator),
        None => GenerationHandle::Shared(guard),
    }
}

/// A [`TextGenerator`] wrapper whose inner provider can be replaced at
/// runtime (ACP `_cc.leafai/provider/set`). Turn code locks the outer
/// `Arc<Mutex<dyn TextGenerator>>` as usual and generates through the
/// wrapper, which delegates to the *current* inner provider; a swap simply
/// stores a new inner handle — in-flight generations are unaffected (they
/// hold their own `Arc` clone of the previous provider).
pub struct HotSwapProvider {
    inner: std::sync::RwLock<SharedProvider>,
}

impl HotSwapProvider {
    /// Wraps `provider` as the initial inner provider.
    pub fn new(provider: SharedProvider) -> Self {
        Self { inner: std::sync::RwLock::new(provider) }
    }

    /// Clones the current inner provider handle.
    fn current(&self) -> SharedProvider {
        self.inner.read().unwrap_or_else(|poisoned| poisoned.into_inner()).clone()
    }
}

impl fmt::Debug for HotSwapProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HotSwapProvider").finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl TextGenerator for HotSwapProvider {
    async fn generate_text(&mut self, messages: Messages) -> DriftProviderResult<GenerateResponse> {
        let provider = self.current();
        provider.lock().await.generate_text(messages).await
    }

    async fn generate_text_with_tools(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
    ) -> DriftProviderResult<GenerateResponse> {
        let provider = self.current();
        provider.lock().await.generate_text_with_tools(messages, tools).await
    }

    async fn generate_text_with_tools_streaming(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
        sink: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        let provider = self.current();
        provider.lock().await.generate_text_with_tools_streaming(messages, tools, sink).await
    }

    fn set_tool_documentation(&mut self, docs: String) {
        let provider = self.current();
        // Sync trait method over an async mutex. Every drift call site holds
        // the outer provider mutex when calling this, which guarantees the
        // inner lock is uncontended (generations also run under the outer
        // guard), so a plain block_on neither panics on a current-thread
        // runtime nor actually waits.
        futures::executor::block_on(async {
            provider.lock().await.set_tool_documentation(docs);
        });
    }

    fn swap(&self, next: SharedProvider) -> DriftProviderResult<()> {
        let mut guard = self.inner.write().unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = next;
        Ok(())
    }

    /// Snapshots whatever is the current inner provider. A later [`swap`](Self::swap)
    /// does not affect a snapshot already taken, matching how an in-flight
    /// generation already keeps its own handle to the provider it started on.
    async fn snapshot(&self) -> Option<Box<dyn TextGenerator>> {
        let provider = self.current();
        provider.lock().await.snapshot().await
    }
}

#[async_trait::async_trait]
impl TextGenerator for DriftProvider {
    async fn generate_text(&mut self, messages: Messages) -> DriftProviderResult<GenerateResponse> {
        DriftProvider::generate_text(self, messages).await
    }

    async fn generate_text_with_tools(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
    ) -> DriftProviderResult<GenerateResponse> {
        DriftProvider::generate_text_with_tools(self, messages, tools).await
    }

    async fn generate_text_with_tools_streaming(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
        sink: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        DriftProvider::generate_text_with_tools_streaming(self, messages, tools, sink).await
    }

    fn set_tool_documentation(&mut self, docs: String) {
        DriftProvider::set_tool_documentation(self, docs);
    }

    /// Every client is a plain value: the only per-call state is the request
    /// itself, and cross-request limits (`concurrency_key`) are enforced with
    /// process-wide file locks, not by anything inside this struct. A clone is
    /// therefore exactly as good as the original.
    async fn snapshot(&self) -> Option<Box<dyn TextGenerator>> {
        Some(Box::new(self.clone()))
    }
}

impl DriftProvider {
    /// Streams one generation, falling back once to [`DriftProviderConfig::fallback_model`] when
    /// the main model's request is rejected for a capacity reason before any of its answer
    /// reached `sink`.
    pub async fn generate_text_with_tools_streaming(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
        sink: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        let Some(fallback) = self.fallback_provider() else {
            return self.stream_once(messages, tools, sink).await;
        };
        // The forwarder tells whether the client has already been shown part of an answer: if it
        // has, a second model's answer would be appended to the first's, so no fallback then.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamDelta>();
        let forward_to = sink.clone();
        let forwarder = async move {
            let mut spoke = false;
            while let Some(delta) = rx.recv().await {
                spoke |= matches!(delta, StreamDelta::Text(_) | StreamDelta::Reasoning(_));
                let _ = forward_to.send(delta);
            }
            spoke
        };
        let (first, spoke) =
            tokio::join!(self.stream_once(messages.clone(), tools.clone(), tx), forwarder);
        match first {
            Err(err) if may_fall_back(&err, spoke) => {
                tracing::warn!(
                    model = %self.config.model,
                    fallback = %fallback.config.model,
                    "main model rejected the request ({err}); asking the fallback model"
                );
                let mut fallback = fallback;
                let mut out = fallback.stream_once(messages, tools, sink).await?;
                out.model_used = Some(fallback.config.model.clone());
                Ok(out)
            }
            other => other,
        }
    }

    /// One streaming attempt against this provider's own model.
    async fn stream_once(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
        sink: tokio::sync::mpsc::UnboundedSender<StreamDelta>,
    ) -> DriftProviderResult<GenerateResponse> {
        // Helper to attach tools + the stop-before-next-step hook to a builder.
        // `$input_includes_cached` says whether this provider's `input_tokens`
        // is the *total* prompt size (cached_tokens is a subset — every
        // OpenAI-shaped API) or already excludes the cached portion
        // (Anthropic's native semantics) — see `token_usage_from_aisdk`.
        macro_rules! stream_arm {
            ($p:expr, $input_includes_cached:expr) => {{
                let mut builder =
                    Self::build_request_builder($p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                builder = builder.stop_when(|_| true);
                if self.config.stream_include_usage {
                    // OpenAI chat-completions providers only emit token usage in
                    // the terminal SSE chunk when this flag is present. aisdk omits
                    // it by default, so inject it via the public body passthrough
                    // (streaming request only).
                    builder = builder
                        .body(serde_json::json!({"stream_options": {"include_usage": true}}));
                }
                let mut req = builder.build();
                let mut resp = req.stream_text().await?;
                let mut generated = Self::drain_stream(
                    &mut resp.stream,
                    &sink,
                    &self.config.provider_type,
                    &self.config.model,
                )
                .await?;
                // aisdk populates usage from the stream's Done chunk; available
                // only after the stream is fully drained.
                let u = resp.usage().await;
                generated.usage = Some(token_usage_from_aisdk(&u, $input_includes_cached));
                Ok(generated)
            }};
        }

        match &mut self.provider {
            ProviderEnum::OpenAI(p) => stream_arm!(p, true),
            ProviderEnum::Anthropic(p) => stream_arm!(p, false),
            ProviderEnum::Deepseek(p) => stream_arm!(p, true),
            ProviderEnum::Llama(p) => stream_arm!(p, true),
            ProviderEnum::OpenAICompatible(p) => stream_arm!(p, true),
            ProviderEnum::AnthropicNative(client) => {
                client
                    .generate_text_with_tools_streaming(
                        &messages,
                        tools.as_ref(),
                        self.config.effective_max_tokens(),
                        self.config.temperature,
                        sink,
                    )
                    .await
            }
            ProviderEnum::AnthropicCompatible(client) => {
                client
                    .generate_text_with_tools_streaming(
                        &messages,
                        tools.as_ref(),
                        self.config.effective_max_tokens(),
                        self.config.temperature,
                        sink,
                    )
                    .await
            }
            ProviderEnum::ChatGpt(client) => {
                client.generate_text_with_tools_streaming(&messages, tools.as_ref(), sink).await
            }
        }
    }
}

/// Mock provider that returns preset responses for testing.
pub struct MockProvider {
    responses: Vec<GenerateResponse>,
    index: usize,
    last_messages: Option<Messages>,
}

impl MockProvider {
    /// Creates a new MockProvider with a sequence of preset responses.
    pub fn new(responses: Vec<GenerateResponse>) -> Self {
        Self { responses, index: 0, last_messages: None }
    }

    /// Returns the messages from the most recent `generate_text` call.
    pub fn last_messages(&self) -> Option<&Messages> {
        self.last_messages.as_ref()
    }
}

#[async_trait::async_trait]
impl TextGenerator for MockProvider {
    async fn generate_text(&mut self, messages: Messages) -> DriftProviderResult<GenerateResponse> {
        self.last_messages = Some(messages);
        if self.index >= self.responses.len() {
            return Err(DriftProviderError::InitializationError(
                "no more mock responses — all preset responses exhausted".into(),
            ));
        }
        let response = self.responses[self.index].clone();
        self.index += 1;
        Ok(response)
    }

    async fn generate_text_with_tools(
        &mut self,
        messages: Messages,
        _tools: Option<ToolList>,
    ) -> DriftProviderResult<GenerateResponse> {
        self.last_messages = Some(messages);
        if self.index >= self.responses.len() {
            return Err(DriftProviderError::InitializationError(
                "no more mock responses — all preset responses exhausted".into(),
            ));
        }
        let response = self.responses[self.index].clone();
        self.index += 1;
        Ok(response)
    }
}

/// Enables tests to share a MockProvider via `Arc<Mutex<>>` and inspect captured messages.
#[async_trait::async_trait]
impl TextGenerator for Arc<Mutex<MockProvider>> {
    async fn generate_text(&mut self, messages: Messages) -> DriftProviderResult<GenerateResponse> {
        self.lock().await.generate_text(messages).await
    }

    async fn generate_text_with_tools(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
    ) -> DriftProviderResult<GenerateResponse> {
        self.lock().await.generate_text_with_tools(messages, tools).await
    }
}

// ============================================================================
// Section: Configuration Types
// ============================================================================

/// Divisor applied to `context_window` when deriving a default output budget:
/// the model may spend up to 1/8 of the total window on a single reply,
/// leaving the remaining 7/8 for input (history, tool results, system
/// prompt).
const MAX_TOKENS_WINDOW_DIVISOR: u32 = 8;

/// Bounds for the derived output budget. The floor keeps replies substantive
/// on small windows; the ceiling stays under the hard output caps many
/// providers enforce (8K–64K depending on model), so a derived default never
/// itself triggers an API-side rejection.
const MIN_DERIVED_MAX_TOKENS: u32 = 4096;

const MAX_DERIVED_MAX_TOKENS: u32 = 32768;

pub(crate) use claude_code::anthropic_beta_for_model;

/// Anthropic OAuth access tokens (as issued by `claude setup-token` / the
/// Claude Code login flow) are prefixed `sk-ant-oat`, distinct from a
/// standard Anthropic API key's `sk-ant-api` prefix. Used to auto-detect
/// `auth_type: bearer` when a config/caller omits `auth_type` entirely, so
/// pasting an OAuth token into `api_key` "just works" without also having
/// to know and set the separate `auth_type` field.
///
/// Deliberately narrow: only the documented, stable OAuth token prefix is
/// treated as bearer-worthy. Anything else (a plain API key, a third-party
/// compatible endpoint's own token shape, an empty string) defaults to the
/// existing `x-api-key` behavior, matching prior behavior for every case
/// that isn't an actual Claude Code OAuth token.
pub(crate) const ANTHROPIC_OAUTH_TOKEN_PREFIX: &str = "sk-ant-oat";

/// Returns `true` when `api_key` looks like an Anthropic OAuth access token
/// (see [`ANTHROPIC_OAUTH_TOKEN_PREFIX`]) rather than a standard API key.
pub(crate) fn looks_like_anthropic_oauth_token(api_key: &str) -> bool {
    api_key.starts_with(ANTHROPIC_OAUTH_TOKEN_PREFIX)
}

/// Resolves the *effective* auth type for an Anthropic-family provider
/// (`anthropic` and `anthropic-compatible`): an explicit `auth_type` always
/// wins (including a value other than `"bearer"`, e.g. an explicit
/// `"api-key"` used to force `x-api-key` even for a token that happens to
/// look like an OAuth token). Only when `auth_type` is entirely unset does
/// this fall back to [`looks_like_anthropic_oauth_token`], so existing
/// configs that already set `auth_type` explicitly are completely
/// unaffected by this detection.
pub(crate) fn effective_anthropic_auth_type(
    auth_type: Option<&str>,
    api_key: &str,
) -> Option<String> {
    match auth_type {
        Some(explicit) => Some(explicit.to_string()),
        None if looks_like_anthropic_oauth_token(api_key) => Some("bearer".to_string()),
        None => None,
    }
}

/// Request fields drift itself decides, which `extra_body` may not replace: letting a config
/// silently swap the model, the conversation or the tool list would make a request do something
/// other than what the session believes it is doing.
const RESERVED_BODY_KEYS: &[&str] = &[
    "model",
    "messages",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
];

/// The provider's `extra_body` as a JSON value, checked against [`RESERVED_BODY_KEYS`]; `None` when
/// there is none.
fn checked_extra_body(
    config: &DriftProviderConfig,
) -> DriftProviderResult<Option<serde_json::Value>> {
    if config.extra_body.is_empty() {
        return Ok(None);
    }
    validate_extra_body(&config.extra_body)?;
    Ok(Some(serde_json::Value::Object(config.extra_body.clone())))
}

/// Refuses an `extra_body` that names a field drift sets itself.
fn validate_extra_body(
    extra: &serde_json::Map<String, serde_json::Value>,
) -> DriftProviderResult<()> {
    let mut clashes: Vec<&str> =
        extra.keys().map(String::as_str).filter(|k| RESERVED_BODY_KEYS.contains(k)).collect();
    if clashes.is_empty() {
        return Ok(());
    }
    clashes.sort_unstable();
    Err(DriftProviderError::InvalidConfig(format!(
        "extra_body may not set {}: drift sets those itself (use the provider's own settings: \
         model, max_tokens, stream_include_usage, ...)",
        clashes.join(", ")
    )))
}

/// Configuration for creating a DriftProvider instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DriftProviderConfig {
    /// The type of provider (e.g., "openai", "anthropic", "deepseek", "llama").
    pub provider_type: String,

    /// Optional API key. If not provided, will try to read from environment variables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,

    /// Optional base URL for the API endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,

    /// The model name to use (e.g., "gpt-4o", "claude-3-opus").
    pub model: String,

    /// Optional maximum number of tokens to generate (output side). When
    /// unset, the effective budget is derived from `context_window` — see
    /// [`effective_max_tokens`](DriftProviderConfig::effective_max_tokens).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,

    /// Optional temperature setting (0.0 - 1.0).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,

    /// When true, streaming requests inject `stream_options: { include_usage:
    /// true }` so OpenAI chat-completions providers emit token usage in the
    /// terminal SSE chunk. Default false (opt-in: some compatible endpoints
    /// reject the field).
    #[serde(default)]
    pub stream_include_usage: bool,

    /// Total context-window size of the model (input side), in tokens.
    /// Reported to ACP clients as the usage denominator (`UsageUpdate.size`)
    /// and used to derive a default `max_tokens` when that field is unset.
    /// `None` when unknown, in which case clients receive `0` and show no
    /// context budget.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,

    /// Anthropic-compatible providers only: when true, assistant tool calls
    /// and tool results are flattened into plain-text messages (the legacy
    /// wire format) instead of native `tool_use` / `tool_result` content
    /// blocks. Default false (native blocks); enable only for endpoints that
    /// reject block-structured message content.
    #[serde(default)]
    pub flatten_tool_messages: bool,

    /// Optional HTTP proxy URL. When set, reqwest clients are configured with
    /// `Proxy::http(url)`. Applied from the active profile at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http_proxy: Option<String>,

    /// Optional HTTPS proxy URL. When set, reqwest clients are configured with
    /// `Proxy::https(url)`. Applied from the active profile at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub https_proxy: Option<String>,

    /// Skip TLS certificate verification (for transparent MITM proxy).
    #[serde(default)]
    pub tls_skip_verify: bool,

    /// Authentication type: "api-key" (default) sends `x-api-key` header,
    /// "bearer" sends `Authorization: Bearer <token>` (for OAuth tokens).
    ///
    /// When left unset for an `anthropic`/`anthropic-compatible`
    /// `provider_type`, this is auto-detected from `api_key`'s shape: a
    /// value prefixed `sk-ant-oat` (Anthropic's documented OAuth access
    /// token prefix) selects "bearer"; anything else keeps "api-key". Set
    /// this field explicitly to override that detection in either
    /// direction -- an explicit value here always wins. See
    /// [`effective_anthropic_auth_type`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_type: Option<String>,

    /// Anthropic-Beta header value. Defaults to the Claude Code beta feature
    /// set. Set explicitly to update without recompiling. Only meaningful for
    /// `provider_type: "anthropic"` with `auth_type: "bearer"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_beta: Option<String>,

    /// Claude Code version advertised in `User-Agent` and
    /// `x-anthropic-billing-header` (`cc_version=<version>`). When unset,
    /// defaults to [`claude_code::DEFAULT_CC_VERSION`]. Only meaningful for
    /// `provider_type: "anthropic"` with `auth_type: "bearer"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc_version: Option<String>,

    /// Claude Code entrypoint advertised in `x-anthropic-billing-header`
    /// (`cc_entrypoint=<entrypoint>`), `X-App`, and `User-Agent`. Defaults to
    /// `"cli"`. Only meaningful for `provider_type: "anthropic"` with
    /// `auth_type: "bearer"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc_entrypoint: Option<String>,

    /// Whether this provider's "thinking mode" requires every replayed
    /// assistant message to carry a `reasoning_content` field, even an empty
    /// one, rather than omitting it on a turn that produced no reasoning.
    /// `None` (the default) falls back to
    /// [`DriftProviderConfig::default_requires_reasoning_content`], which is
    /// true only for DeepSeek. Set explicitly (`Some(true)`/`Some(false)`) to
    /// override that default for a specific provider/model -- e.g. to enable
    /// it for a DeepSeek-compatible proxy under a different `provider_type`,
    /// or to disable it if a future DeepSeek API relaxes the requirement.
    /// See [`DriftProviderConfig::effective_requires_reasoning_content`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requires_reasoning_content: Option<bool>,

    /// Extra HTTP headers merged into every request the provider sends.
    /// Independent of the auth header (which the provider still sets from
    /// `api_key`/`auth_type`); forwarded verbatim — the provider layer does
    /// not interpret them.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub custom_headers: HashMap<String, String>,

    /// Optional identifier naming the underlying account/token this
    /// provider entry actually talks to, so drift can serialize concurrent
    /// requests against it -- currently honored only by the Anthropic
    /// native (OAuth bearer) client, whose backend has been observed to
    /// reject requests sharing the same OAuth token when too many land
    /// within a short window of each other, even though the account is
    /// far from saturated overall. In `config.yaml` this is derived
    /// automatically from a provider entry's `credential:` reference (see
    /// `drift::config::CredentialConfig`) -- every provider entry pointing
    /// at the same named credential shares the same `concurrency_key`
    /// here, so requests against that shared credential serialize against
    /// each other via a cross-process OS-level advisory file lock/semaphore
    /// under `~/.drift/locks/<key>/`, not just within one process (see
    /// [`crate::concurrency_lock`]'s module doc). `None` (the default, and
    /// what a provider with no `credential:` reference gets) means "don't
    /// serialize this provider's requests at all".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub concurrency_key: Option<String>,

    /// How many requests sharing `concurrency_key` may be in flight at
    /// once, across every process on the machine. Only meaningful when
    /// `concurrency_key` is `Some`; ignored otherwise. `0` is treated the
    /// same as `1` (a single-slot mutex, not "unlimited") -- see
    /// [`crate::concurrency_lock::acquire_blocking`]'s doc.
    #[serde(default)]
    pub max_concurrency: u32,

    /// `provider_type: "openai-chatgpt"` only: overrides the path to
    /// drift's own ChatGPT-subscription credential file (written by
    /// `drift auth chatgpt-login`). When unset, defaults to
    /// `~/.drift/chatgpt_auth.json` -- see
    /// [`crate::chatgpt_auth::default_auth_path`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chatgpt_auth_path: Option<String>,

    /// Default reasoning effort for providers/models with native thinking controls
    /// (for example `low`, `medium`, `high`). Unset sends nothing and the model's own default
    /// applies. Reasoning is output you are billed for, so this is the main quota control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Override automatic model detection for compatible gateways or disable the control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_control: Option<ThinkingControl>,

    /// Model calls one user turn may make before drift pauses and asks the user to continue.
    /// Every call resends the whole conversation. `0` means unlimited; unset uses
    /// [`Self::DEFAULT_CHATGPT_GENERATIONS_PER_TURN`] for `openai-chatgpt` and no limit elsewhere.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_generations_per_turn: Option<u32>,

    /// `aliyun` only: the region whose endpoint to use. Empty means mainland China. See
    /// [`aliyun::base_url`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,

    /// `aliyun` only: the workspace id, which the international regions put in the host name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,

    /// Extra JSON fields merged into the top level of every chat-completions request body, for
    /// settings a provider has that drift does not model (Qwen's `enable_thinking`, `top_k`, ...).
    /// Applies to `openai`, `openai-compatible`, `aliyun`, `deepseek` and `llama`/`ollama` (the
    /// Anthropic and ChatGPT clients build their own bodies and ignore it). A key drift itself sets for the request (`model`, `messages`, `tools`, `stream`,
    /// ...) is refused when the provider is built, never silently overridden.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub extra_body: serde_json::Map<String, serde_json::Value>,

    /// A second model, on the same endpoint and credential, to ask once when the main model's
    /// request is rejected for a capacity reason: HTTP 429, 408 or any 5xx. A request the main
    /// model got wrong (400, 401, 403, 404, ...) is not retried, and neither is one that failed
    /// after it started to answer, so a fallback can neither hide a broken credential nor repeat
    /// output or tool calls. The choice is per request: the next one tries the main model again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_model: Option<String>,
}

impl DriftProviderConfig {
    /// A subscription is a shared quota, so a runaway tool loop is capped by default.
    pub const DEFAULT_CHATGPT_GENERATIONS_PER_TURN: u32 = 150;

    /// The per-turn model-call ceiling in force, `None` when unlimited.
    pub fn effective_max_generations_per_turn(&self) -> Option<u32> {
        match self.max_generations_per_turn {
            Some(0) => None,
            Some(n) => Some(n),
            None if self.provider_type == "openai-chatgpt" => {
                Some(Self::DEFAULT_CHATGPT_GENERATIONS_PER_TURN)
            }
            None => None,
        }
    }

    /// Rejects an effort value the request body could not carry. The backend owns the list of
    /// accepted names (it has grown over time), so only the shape is checked here.
    pub fn validate_reasoning_effort(effort: &str) -> Result<(), String> {
        let ok = !effort.is_empty()
            && effort.len() <= 32
            && effort
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
        if ok {
            Ok(())
        } else {
            Err(format!(
                "reasoning_effort {effort:?} must be 1-32 characters of a-z, 0-9, '-' or '_' (for example \"low\" or \"high\")"
            ))
        }
    }

    /// Creates a new DriftProviderConfig with the minimal required fields.
    pub fn new(provider_type: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider_type: provider_type.into(),
            api_key: None,
            base_url: None,
            model: model.into(),
            max_tokens: None,
            temperature: None,
            stream_include_usage: false,
            context_window: None,
            flatten_tool_messages: false,
            http_proxy: None,
            https_proxy: None,
            tls_skip_verify: false,
            auth_type: None,
            anthropic_beta: None,
            cc_version: None,
            cc_entrypoint: None,
            requires_reasoning_content: None,
            custom_headers: HashMap::new(),
            concurrency_key: None,
            max_concurrency: 0,
            chatgpt_auth_path: None,
            reasoning_effort: None,
            thinking_control: None,
            max_generations_per_turn: None,
            region: None,
            workspace_id: None,
            extra_body: serde_json::Map::new(),
            fallback_model: None,
        }
    }

    /// Sets the API key.
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Sets the base URL.
    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = Some(base_url.into());
        self
    }

    /// Sets the maximum tokens.
    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = Some(max_tokens);
        self
    }

    /// Sets the temperature.
    pub fn with_temperature(mut self, temperature: f32) -> Self {
        self.temperature = Some(temperature);
        self
    }

    /// Enables `stream_options.include_usage` injection for streaming requests
    /// (OpenAI chat-completions providers only).
    pub fn with_stream_include_usage(mut self, enabled: bool) -> Self {
        self.stream_include_usage = enabled;
        self
    }

    /// Sets the model's total context-window size, reported to ACP clients as
    /// the usage denominator.
    pub fn with_context_window(mut self, context_window: u32) -> Self {
        self.context_window = Some(context_window);
        self
    }

    /// Anthropic-compatible providers only: flattens tool calls / tool results
    /// into plain-text messages instead of native content blocks (fallback for
    /// endpoints that reject block-structured content).
    pub fn with_flatten_tool_messages(mut self, flatten: bool) -> Self {
        self.flatten_tool_messages = flatten;
        self
    }

    /// Sets an HTTP proxy URL for the reqwest client (from profile).
    pub fn with_http_proxy(mut self, url: impl Into<String>) -> Self {
        self.http_proxy = Some(url.into());
        self
    }

    /// Sets an HTTPS proxy URL for the reqwest client (from profile).
    pub fn with_https_proxy(mut self, url: impl Into<String>) -> Self {
        self.https_proxy = Some(url.into());
        self
    }

    /// Sets the authentication type ("api-key" or "bearer") explicitly,
    /// overriding the automatic detection described on
    /// [`DriftProviderConfig::auth_type`].
    pub fn with_auth_type(mut self, auth_type: impl Into<String>) -> Self {
        self.auth_type = Some(auth_type.into());
        self
    }

    /// Sets the Anthropic-Beta header value (Anthropic OAuth provider only).
    pub fn with_anthropic_beta(mut self, beta: impl Into<String>) -> Self {
        self.anthropic_beta = Some(beta.into());
        self
    }

    /// Sets the Claude Code version (`cc_version` in billing header and `User-Agent`).
    pub fn with_cc_version(mut self, version: impl Into<String>) -> Self {
        self.cc_version = Some(version.into());
        self
    }

    /// Sets the Claude Code entrypoint (`cc_entrypoint` in billing header, `X-App`, and `User-Agent`).
    pub fn with_cc_entrypoint(mut self, entrypoint: impl Into<String>) -> Self {
        self.cc_entrypoint = Some(entrypoint.into());
        self
    }

    /// Sets extra HTTP headers merged into every request the provider sends.
    pub fn with_custom_headers(mut self, headers: HashMap<String, String>) -> Self {
        self.custom_headers = headers;
        self
    }

    /// Sets the concurrency-serialization key and how many requests
    /// sharing it may run at once. See [`Self::concurrency_key`]/
    /// [`Self::max_concurrency`]'s docs for the full explanation.
    pub fn with_concurrency(mut self, key: impl Into<String>, max_concurrency: u32) -> Self {
        self.concurrency_key = Some(key.into());
        self.max_concurrency = max_concurrency;
        self
    }

    /// See [`Self::reasoning_effort`]'s doc.
    pub fn with_reasoning_effort(mut self, effort: impl Into<String>) -> Self {
        self.reasoning_effort = Some(effort.into());
        self
    }

    /// See [`Self::region`]'s doc.
    pub fn with_region(mut self, region: impl Into<String>) -> Self {
        self.region = Some(region.into());
        self
    }

    /// See [`Self::workspace_id`]'s doc.
    pub fn with_workspace_id(mut self, workspace_id: impl Into<String>) -> Self {
        self.workspace_id = Some(workspace_id.into());
        self
    }

    /// See [`Self::fallback_model`]'s doc.
    pub fn with_fallback_model(mut self, model: impl Into<String>) -> Self {
        self.fallback_model = Some(model.into());
        self
    }

    /// See [`Self::extra_body`]'s doc.
    pub fn with_extra_body(mut self, extra: serde_json::Map<String, serde_json::Value>) -> Self {
        self.extra_body = extra;
        self
    }

    /// See [`Self::max_generations_per_turn`]'s doc.
    pub fn with_max_generations_per_turn(mut self, limit: u32) -> Self {
        self.max_generations_per_turn = Some(limit);
        self
    }

    /// `provider_type: "openai-chatgpt"` only: overrides the path to
    /// drift's own ChatGPT-subscription credential file. See
    /// [`Self::chatgpt_auth_path`]'s doc.
    pub fn with_chatgpt_auth_path(mut self, path: impl Into<String>) -> Self {
        self.chatgpt_auth_path = Some(path.into());
        self
    }

    /// Explicitly overrides whether this provider requires every replayed
    /// assistant message to carry a `reasoning_content` field. See
    /// [`Self::requires_reasoning_content`] and
    /// [`Self::effective_requires_reasoning_content`].
    pub fn with_requires_reasoning_content(mut self, enabled: bool) -> Self {
        self.requires_reasoning_content = Some(enabled);
        self
    }

    /// The built-in default for [`Self::effective_requires_reasoning_content`]
    /// when a config leaves `requires_reasoning_content` unset: true only for
    /// DeepSeek (case-insensitive substring match on `provider_type`, so
    /// `"deepseek"`, `"DeepSeek"`, and custom labels like
    /// `"my-deepseek-proxy"` all match), since that's the only provider
    /// family known to reject a replayed assistant message that omits the
    /// field entirely -- with a deterministic 400 ("The reasoning_content in
    /// the thinking mode must be passed back to the API") on every request
    /// built from history containing such a turn.
    pub fn default_requires_reasoning_content(provider_type: &str) -> bool {
        provider_type.to_ascii_lowercase().contains("deepseek")
    }

    /// Whether this config's provider requires every replayed assistant
    /// message to carry a `reasoning_content` field, even an empty one, on a
    /// turn that produced no reasoning. An explicit
    /// `requires_reasoning_content` always wins (in either direction); when
    /// unset, falls back to [`Self::default_requires_reasoning_content`].
    pub fn effective_requires_reasoning_content(&self) -> bool {
        self.requires_reasoning_content
            .unwrap_or_else(|| Self::default_requires_reasoning_content(&self.provider_type))
    }

    /// The output-token budget to send with a request. An explicit
    /// `max_tokens` always wins. When it is unset but `context_window` is
    /// known, the budget is derived as 1/8 of the window, clamped to
    /// [4096, 32768]: 1/8 reserves 7/8 of the window for input, the floor
    /// keeps replies substantive on small windows, and the ceiling stays
    /// under the hard per-response output caps many providers enforce. When
    /// neither field is set this returns `None` — the anthropic-compat path
    /// then falls back to its own compile-time default (the Anthropic-style
    /// API requires the field), while aisdk providers omit it and use the
    /// provider's server-side default.
    pub fn effective_max_tokens(&self) -> Option<u32> {
        self.max_tokens.or_else(|| {
            self.context_window.map(|cw| {
                (cw / MAX_TOKENS_WINDOW_DIVISOR)
                    .clamp(MIN_DERIVED_MAX_TOKENS, MAX_DERIVED_MAX_TOKENS)
            })
        })
    }

    /// Gets the API key from config or environment variable.
    fn get_api_key(&self, env_var: &str) -> DriftProviderResult<String> {
        self.api_key.clone().or_else(|| std::env::var(env_var).ok()).ok_or_else(|| {
            DriftProviderError::MissingConfigField(format!(
                "api_key (or {env_var} environment variable)"
            ))
        })
    }
}

// ============================================================================
// Section: Provider Enum
// ============================================================================

/// Enum wrapping all supported provider types.
#[derive(Debug, Clone)]
enum ProviderEnum {
    OpenAI(OpenAI<DynamicModel>),
    Anthropic(Anthropic<DynamicModel>),
    Deepseek(Deepseek<DynamicModel>),
    Llama(Llama<DynamicModel>),
    OpenAICompatible(OpenAICompatible<DynamicModel>),
    AnthropicCompatible(AnthropicCompatClient),
    AnthropicNative(AnthropicNativeClient),
    ChatGpt(ChatGptClient),
}

impl ProviderEnum {
    /// Returns the name of the provider/model.
    fn name(&self) -> String {
        match self {
            ProviderEnum::OpenAI(p) => p.name(),
            ProviderEnum::Anthropic(p) => p.name(),
            ProviderEnum::Deepseek(p) => p.name(),
            ProviderEnum::Llama(p) => p.name(),
            ProviderEnum::OpenAICompatible(p) => p.name(),
            ProviderEnum::AnthropicCompatible(c) => c.name(),
            ProviderEnum::AnthropicNative(c) => c.name(),
            ProviderEnum::ChatGpt(c) => c.name(),
        }
    }
}

/// Re-attaches any persisted OpenAI-compatible `tool_calls[].extra_content`
/// (e.g., Gemini `thought_signature`) from `drift_core::ProviderReplay` onto
/// `aisdk`'s `ToolCallInfo::extensions` before sending the request.
fn inject_tool_call_extra_content(messages: &mut Messages, provider: &str, model: &str) {
    for msg in messages.iter_mut() {
        let aisdk::core::Message::Assistant(assistant) = msg else { continue };
        let aisdk::core::language_model::LanguageModelResponseContentType::ReasonedResponse {
            tool_calls,
            extensions,
            ..
        } = &mut assistant.content
        else {
            continue;
        };
        let replay = extensions.get::<drift_core::ProviderReplay>();
        let items = replay.items_for(provider, model);
        if items.is_empty() {
            continue;
        }
        for item in items {
            let Some(id) = item.get("tool_call_id").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(extra) = item.get("extra_content") else {
                continue;
            };
            if let Some(tc) = tool_calls.iter_mut().find(|tc| tc.tool.id == id) {
                // SDK extension maps share storage across clones. Keep this
                // request's signature out of history and fallback requests.
                tc.extensions = aisdk::extensions::Extensions::default();
                tc.extensions.insert(ToolCallExtraContent { value: Some(extra.clone()) });
            }
        }
    }
}

/// Builds a `ProviderReplay` from `extra_content` entries captured off
/// `aisdk`'s `ToolCallExtraContent` extension.
fn build_tool_call_extra_content_replay(
    provider: &str,
    model: &str,
    items: Vec<serde_json::Value>,
) -> Option<drift_core::ProviderReplay> {
    (!items.is_empty()).then(|| drift_core::ProviderReplay {
        provider: provider.to_string(),
        model: model.to_string(),
        items,
    })
}

// ============================================================================
// Section: DriftProvider
// ============================================================================

/// The main DriftProvider struct that wraps an aisdk provider.
#[derive(Clone)]
pub struct DriftProvider {
    /// The underlying provider implementation.
    provider: ProviderEnum,

    /// Configuration used to create this provider.
    config: DriftProviderConfig,
}

impl fmt::Debug for DriftProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DriftProvider")
            .field("name", &self.provider.name())
            .field("config", &self.config)
            .finish()
    }
}

impl DriftProvider {
    /// Creates a new DriftProvider from the given configuration.
    ///
    /// # Examples
    ///
    /// ```
    /// use drift_provider::{DriftProvider, DriftProviderConfig};
    ///
    /// let config = DriftProviderConfig::new("openai", "gpt-4o")
    ///     .with_api_key("sk-...");
    /// let provider = DriftProvider::new(config).unwrap();
    /// ```
    pub fn new(config: DriftProviderConfig) -> DriftProviderResult<Self> {
        Self::validate_fallback(&config)?;
        let provider_type = config.provider_type.to_lowercase();
        let provider = match provider_type.as_str() {
            "openai" => Self::create_openai_provider(&config)?,
            "anthropic" => {
                // Detection reads only `config.api_key` (not an env-var
                // fallback): `create_anthropic_native_provider` below
                // requires `config.api_key` to be set directly regardless
                // (it has no env fallback of its own), so basing the
                // routing decision on anything detection couldn't actually
                // route to would just trade one missing-field error for a
                // more confusing one.
                let effective_auth_type = effective_anthropic_auth_type(
                    config.auth_type.as_deref(),
                    config.api_key.as_deref().unwrap_or_default(),
                );
                if effective_auth_type.as_deref() == Some("bearer") {
                    Self::create_anthropic_native_provider(&config)?
                } else {
                    Self::create_anthropic_provider(&config)?
                }
            }
            "deepseek" => Self::create_deepseek_provider(&config)?,
            "llama" | "ollama" => Self::create_llama_provider(&config)?,
            "openai-compatible" => Self::create_openaicompatible_provider(&config)?,
            t if aliyun::is_aliyun_type(t) => Self::create_aliyun_provider(&config)?,
            "anthropic-compatible" => Self::create_anthropic_compatible_provider(&config)?,
            "openai-chatgpt" => Self::create_chatgpt_provider(&config)?,
            _ => {
                return Err(DriftProviderError::UnsupportedProviderType(provider_type));
            }
        };

        Ok(Self { provider, config })
    }

    /// Refuses a `fallback_model` that is the main model: the "fallback" would just repeat the
    /// request that was rejected.
    fn validate_fallback(config: &DriftProviderConfig) -> DriftProviderResult<()> {
        match config.fallback_model.as_deref().map(str::trim) {
            Some(fallback) if !fallback.is_empty() && fallback == config.model => {
                Err(DriftProviderError::InvalidConfig(format!(
                    "fallback_model {fallback:?} is the same as model; name a different model"
                )))
            }
            _ => Ok(()),
        }
    }

    /// A provider for the fallback model: this provider's configuration with only the model
    /// changed (same endpoint, credential, headers and extra body), or `None` when no fallback is
    /// configured or it could not be built.
    fn fallback_provider(&self) -> Option<DriftProvider> {
        let model = self.config.fallback_model.as_deref()?.trim();
        if model.is_empty() {
            return None;
        }
        let mut config = self.config.clone();
        config.model = model.to_string();
        config.fallback_model = None;
        match DriftProvider::new(config) {
            Ok(provider) => Some(provider),
            Err(e) => {
                tracing::warn!("fallback model {model:?} could not be set up: {e}");
                None
            }
        }
    }

    fn log_fallback(&self, fallback: &DriftProvider, err: &DriftProviderError) {
        tracing::warn!(
            model = %self.config.model,
            fallback = %fallback.config.model,
            "main model rejected the request ({err}); asking the fallback model"
        );
    }

    /// Creates an OpenAI provider.
    fn create_openai_provider(config: &DriftProviderConfig) -> DriftProviderResult<ProviderEnum> {
        let api_key = config.get_api_key("OPENAI_API_KEY")?;
        let mut builder =
            OpenAI::<DynamicModel>::builder().model_name(config.model.clone()).api_key(api_key);

        if let Some(base_url) = &config.base_url {
            builder = builder.base_url(base_url);
        }

        if !config.custom_headers.is_empty() {
            builder = builder.headers(config.custom_headers.clone());
        }

        if let Some(extra) = checked_extra_body(config)? {
            builder = builder.body(extra);
        }

        let inner = builder.build()?;
        Ok(ProviderEnum::OpenAI(inner))
    }

    /// Creates an Anthropic provider.
    fn create_anthropic_provider(
        config: &DriftProviderConfig,
    ) -> DriftProviderResult<ProviderEnum> {
        let api_key = config.get_api_key("ANTHROPIC_API_KEY")?;
        let mut builder =
            Anthropic::<DynamicModel>::builder().model_name(config.model.clone()).api_key(api_key);

        if let Some(base_url) = &config.base_url {
            builder = builder.base_url(base_url);
        }

        if !config.custom_headers.is_empty() {
            builder = builder.headers(config.custom_headers.clone());
        }

        let inner = builder.build()?;
        Ok(ProviderEnum::Anthropic(inner))
    }

    /// Creates an Anthropic native (bearer auth) provider.
    fn create_anthropic_native_provider(
        config: &DriftProviderConfig,
    ) -> DriftProviderResult<ProviderEnum> {
        let api_key = config.api_key.clone().ok_or_else(|| {
            DriftProviderError::MissingConfigField(
                "api_key for Anthropic native (bearer) provider".into(),
            )
        })?;
        let base_url =
            config.base_url.clone().unwrap_or_else(|| "https://api.anthropic.com/v1".to_string());

        let mut client =
            anthropic_native::AnthropicNativeClient::new(base_url, api_key, config.model.clone());
        client.thinking_profile = thinking::profile(config);
        client.default_reasoning_effort = config.reasoning_effort.clone();
        if let Some(ref url) = config.http_proxy {
            client = client.with_http_proxy(url.clone());
        }
        if let Some(ref url) = config.https_proxy {
            client = client.with_https_proxy(url.clone());
        }
        if let Some(ref beta) = config.anthropic_beta {
            client = client.with_anthropic_beta(beta.clone());
        }
        if let Some(ref version) = config.cc_version {
            client = client.with_cc_version(version.clone());
        }
        if let Some(ref entrypoint) = config.cc_entrypoint {
            client = client.with_cc_entrypoint(entrypoint.clone());
        }
        if config.tls_skip_verify {
            client = client.with_tls_skip_verify(true);
        }
        if !config.custom_headers.is_empty() {
            client = client.with_custom_headers(config.custom_headers.clone());
        }
        if let Some(ref key) = config.concurrency_key {
            client = client.with_concurrency(key.clone(), config.max_concurrency);
        }
        Ok(ProviderEnum::AnthropicNative(client))
    }

    /// Creates a ChatGPT-subscription OAuth provider. Reads/refreshes
    /// credentials from drift's own credential file (`drift auth
    /// chatgpt-login`) instead of a static `api_key` -- see
    /// [`chatgpt_auth`]'s module doc.
    fn create_chatgpt_provider(config: &DriftProviderConfig) -> DriftProviderResult<ProviderEnum> {
        let base_url = config
            .base_url
            .clone()
            .unwrap_or_else(|| chatgpt_auth::CHATGPT_BACKEND_BASE_URL.to_string());
        let auth_path = match &config.chatgpt_auth_path {
            // `~` expansion: `chatgpt_auth_path` in config.yaml is a plain
            // string through serde, with no shell in between to expand a
            // leading `~` itself -- see `expand_tilde`'s doc. Matters in
            // particular for running several independent ChatGPT-account
            // logins side by side, each with its own `~/...`-style path.
            Some(p) => chatgpt_auth::expand_tilde(std::path::Path::new(p)),
            None => chatgpt_auth::default_auth_path()?,
        };

        let mut client = ChatGptClient::new(base_url, config.model.clone(), auth_path)
            .with_reasoning_effort(config.reasoning_effort.clone());
        client.thinking_profile = thinking::profile(config);
        if let Some(ref url) = config.http_proxy {
            client = client.with_http_proxy(url.clone());
        }
        if let Some(ref url) = config.https_proxy {
            client = client.with_https_proxy(url.clone());
        }
        if !config.custom_headers.is_empty() {
            client = client.with_custom_headers(config.custom_headers.clone());
        }
        Ok(ProviderEnum::ChatGpt(client))
    }

    /// Creates a Deepseek provider.
    fn create_deepseek_provider(config: &DriftProviderConfig) -> DriftProviderResult<ProviderEnum> {
        let api_key = config.get_api_key("DEEPSEEK_API_KEY")?;
        let mut builder =
            Deepseek::<DynamicModel>::builder().model_name(config.model.clone()).api_key(api_key);

        if let Some(base_url) = &config.base_url {
            builder = builder.base_url(base_url);
        }

        if !config.custom_headers.is_empty() {
            builder = builder.headers(config.custom_headers.clone());
        }

        if let Some(extra) = checked_extra_body(config)? {
            builder = builder.body(extra);
        }

        let inner = builder.build()?;
        Ok(ProviderEnum::Deepseek(inner))
    }

    /// Creates a Llama provider.
    fn create_llama_provider(config: &DriftProviderConfig) -> DriftProviderResult<ProviderEnum> {
        let api_key = config.get_api_key("LLAMA_API_KEY").unwrap_or_else(|_| "ollama".to_string());
        let mut builder =
            Llama::<DynamicModel>::builder().model_name(config.model.clone()).api_key(api_key);

        if let Some(base_url) = &config.base_url {
            builder = builder.base_url(base_url);
        }

        if let Some(extra) = checked_extra_body(config)? {
            builder = builder.body(extra);
        }

        let inner = builder.build()?;
        Ok(ProviderEnum::Llama(inner))
    }

    /// Creates an OpenAICompatible provider.
    fn create_openaicompatible_provider(
        config: &DriftProviderConfig,
    ) -> DriftProviderResult<ProviderEnum> {
        let api_key = config.api_key.clone().unwrap_or_else(|| "not-needed".to_string());
        let base_url = config.base_url.clone().ok_or_else(|| {
            DriftProviderError::MissingConfigField("base_url for OpenAICompatible provider".into())
        })?;
        Self::build_openai_compatible(config, api_key, base_url)
    }

    /// Creates an Alibaba Cloud (Model Studio / DashScope) provider: the OpenAI-compatible client
    /// pointed at the endpoint the region and workspace select. An explicit `base_url` wins, so a
    /// proxy or a private endpoint still works; the key falls back to `DASHSCOPE_API_KEY`.
    fn create_aliyun_provider(config: &DriftProviderConfig) -> DriftProviderResult<ProviderEnum> {
        let api_key = config.get_api_key(aliyun::API_KEY_ENV)?;
        let base_url = match config.base_url.clone() {
            Some(url) => url,
            None => aliyun::base_url(config.region.as_deref(), config.workspace_id.as_deref())
                .map_err(|e| DriftProviderError::InvalidConfig(e.to_string()))?,
        };
        Self::build_openai_compatible(config, api_key, base_url)
    }

    /// The OpenAI-compatible client both `openai-compatible` and `aliyun` use: key, base URL,
    /// custom headers and the provider's own extra body fields.
    fn build_openai_compatible(
        config: &DriftProviderConfig,
        api_key: String,
        base_url: String,
    ) -> DriftProviderResult<ProviderEnum> {
        let builder = OpenAICompatible::<DynamicModel>::builder()
            .model_name(config.model.clone())
            .api_key(api_key)
            .base_url(base_url);

        let builder = if config.custom_headers.is_empty() {
            builder
        } else {
            builder.headers(config.custom_headers.clone())
        };

        let builder = match checked_extra_body(config)? {
            Some(extra) => builder.body(extra),
            None => builder,
        };

        let inner = builder.build()?;
        Ok(ProviderEnum::OpenAICompatible(inner))
    }

    /// Creates an AnthropicCompatible provider.
    fn create_anthropic_compatible_provider(
        config: &DriftProviderConfig,
    ) -> DriftProviderResult<ProviderEnum> {
        let api_key = config.api_key.clone().ok_or_else(|| {
            DriftProviderError::MissingConfigField(
                "api_key for AnthropicCompatible provider".into(),
            )
        })?;
        let base_url = config.base_url.clone().ok_or_else(|| {
            DriftProviderError::MissingConfigField(
                "base_url for AnthropicCompatible provider".into(),
            )
        })?;

        let effective_auth_type =
            effective_anthropic_auth_type(config.auth_type.as_deref(), &api_key);

        let mut client = AnthropicCompatClient::new(base_url, api_key, config.model.clone())
            .with_flatten_tool_messages(config.flatten_tool_messages);
        client.thinking_profile = thinking::profile(config);
        client.default_reasoning_effort = config.reasoning_effort.clone();
        if let Some(ref url) = config.http_proxy {
            client = client.with_http_proxy(url.clone());
        }
        if let Some(ref url) = config.https_proxy {
            client = client.with_https_proxy(url.clone());
        }
        if let Some(auth_type) = effective_auth_type {
            client = client.with_auth_type(auth_type);
        }
        if !config.custom_headers.is_empty() {
            client = client.with_custom_headers(config.custom_headers.clone());
        }
        Ok(ProviderEnum::AnthropicCompatible(client))
    }

    /// Returns the name of the provider/model.
    pub fn name(&self) -> String {
        self.provider.name()
    }

    /// Returns a reference to the configuration.
    pub fn config(&self) -> &DriftProviderConfig {
        &self.config
    }

    /// Sets the tool documentation on the native or compat Anthropic provider.
    pub fn set_tool_documentation(&mut self, docs: String) {
        match &mut self.provider {
            ProviderEnum::AnthropicNative(client) => {
                client.tool_documentation = Some(docs);
            }
            ProviderEnum::AnthropicCompatible(client) => {
                client.tool_documentation = Some(docs);
            }
            _ => {}
        }
    }

    /// Generates text without tool support, returning both text and tool calls.
    ///
    /// This method does not add any tools to the request and does not use stop_when.
    /// It is useful for scenarios where tool calling is not desired, such as
    /// simple evaluation or classification tasks.
    pub async fn generate_text(
        &mut self,
        messages: Messages,
    ) -> DriftProviderResult<GenerateResponse> {
        let Some(mut fallback) = self.fallback_provider() else {
            return self.generate_text_once(messages).await;
        };
        match self.generate_text_once(messages.clone()).await {
            Err(err) if should_fall_back(&err) => {
                self.log_fallback(&fallback, &err);
                let mut out = fallback.generate_text_once(messages).await?;
                out.model_used = Some(fallback.config.model.clone());
                Ok(out)
            }
            other => other,
        }
    }

    async fn generate_text_once(
        &mut self,
        messages: Messages,
    ) -> DriftProviderResult<GenerateResponse> {
        let (response, input_includes_cached) = match &mut self.provider {
            ProviderEnum::OpenAI(p) => {
                let builder = Self::build_request_builder(p.clone(), messages, &self.config);
                let mut req = builder.build();
                (req.generate_text().await?, true)
            }
            ProviderEnum::Anthropic(p) => {
                let builder = Self::build_request_builder(p.clone(), messages, &self.config);
                let mut req = builder.build();
                (req.generate_text().await?, false)
            }
            ProviderEnum::Deepseek(p) => {
                let builder = Self::build_request_builder(p.clone(), messages, &self.config);
                let mut req = builder.build();
                (req.generate_text().await?, true)
            }
            ProviderEnum::Llama(p) => {
                let builder = Self::build_request_builder(p.clone(), messages, &self.config);
                let mut req = builder.build();
                (req.generate_text().await?, true)
            }
            ProviderEnum::OpenAICompatible(p) => {
                let builder = Self::build_request_builder(p.clone(), messages, &self.config);
                let mut req = builder.build();
                (req.generate_text().await?, true)
            }
            ProviderEnum::AnthropicNative(client) => {
                return client
                    .generate_text(
                        &messages,
                        None,
                        self.config.effective_max_tokens(),
                        self.config.temperature,
                    )
                    .await;
            }
            ProviderEnum::AnthropicCompatible(client) => {
                return client
                    .generate_text(
                        &messages,
                        None,
                        self.config.effective_max_tokens(),
                        self.config.temperature,
                    )
                    .await;
            }
            ProviderEnum::ChatGpt(client) => {
                return client.generate_text(&messages, None).await;
            }
        };

        Self::extract_tool_calls_from_response(
            response,
            input_includes_cached,
            &self.config.provider_type,
            &self.config.model,
        )
    }

    /// Convenience method to generate text from messages.
    ///
    /// # Examples
    ///
    /// ```ignore
    /// use aisdk::core::messages::Message;
    ///
    /// let messages = Message::conversation_builder()
    ///     .user("Hello!")
    ///     .build();
    /// let response = provider.generate_text_string(messages, None).await.unwrap();
    /// println!("Response: {}", response);
    /// ```
    pub async fn generate_text_string(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
    ) -> DriftProviderResult<String> {
        let response = match &mut self.provider {
            ProviderEnum::OpenAI(p) => {
                let mut builder = Self::build_request_builder(p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let tools_guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in tools_guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                let mut req = builder.build();
                req.generate_text().await?
            }
            ProviderEnum::Anthropic(p) => {
                let mut builder = Self::build_request_builder(p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let tools_guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in tools_guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                let mut req = builder.build();
                req.generate_text().await?
            }
            ProviderEnum::Deepseek(p) => {
                let mut builder = Self::build_request_builder(p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let tools_guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in tools_guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                let mut req = builder.build();
                req.generate_text().await?
            }
            ProviderEnum::Llama(p) => {
                let mut builder = Self::build_request_builder(p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let tools_guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in tools_guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                let mut req = builder.build();
                req.generate_text().await?
            }
            ProviderEnum::OpenAICompatible(p) => {
                let mut builder = Self::build_request_builder(p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let tools_guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in tools_guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                let mut req = builder.build();
                req.generate_text().await?
            }
            ProviderEnum::AnthropicNative(client) => {
                return client
                    .generate_text(
                        &messages,
                        tools.as_ref(),
                        self.config.effective_max_tokens(),
                        self.config.temperature,
                    )
                    .await
                    .map(|r| r.text);
            }
            ProviderEnum::AnthropicCompatible(client) => {
                return client
                    .generate_text(
                        &messages,
                        tools.as_ref(),
                        self.config.effective_max_tokens(),
                        self.config.temperature,
                    )
                    .await
                    .map(|r| r.text);
            }
            ProviderEnum::ChatGpt(client) => {
                return client.generate_text(&messages, tools.as_ref()).await.map(|r| r.text);
            }
        };

        Ok(response.text().unwrap_or_default())
    }

    /// Generates text with tool support, returning both text and tool calls.
    ///
    /// This method uses a stop hook to interrupt generation after the first LLM
    /// response, before any tools are executed. This allows the caller to handle
    /// tool execution and the conversation loop.
    pub async fn generate_text_with_tools(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
    ) -> DriftProviderResult<GenerateResponse> {
        let Some(mut fallback) = self.fallback_provider() else {
            return self.generate_text_with_tools_once(messages, tools).await;
        };
        match self.generate_text_with_tools_once(messages.clone(), tools.clone()).await {
            Err(err) if should_fall_back(&err) => {
                self.log_fallback(&fallback, &err);
                let mut out = fallback.generate_text_with_tools_once(messages, tools).await?;
                out.model_used = Some(fallback.config.model.clone());
                Ok(out)
            }
            other => other,
        }
    }

    async fn generate_text_with_tools_once(
        &mut self,
        messages: Messages,
        tools: Option<ToolList>,
    ) -> DriftProviderResult<GenerateResponse> {
        let (response, input_includes_cached) = match &mut self.provider {
            ProviderEnum::OpenAI(p) => {
                let mut builder = Self::build_request_builder(p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let tools_guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in tools_guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                builder = builder.stop_when(|_| true);
                let mut req = builder.build();
                (req.generate_text().await?, true)
            }
            ProviderEnum::Anthropic(p) => {
                let mut builder = Self::build_request_builder(p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let tools_guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in tools_guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                builder = builder.stop_when(|_| true);
                let mut req = builder.build();
                (req.generate_text().await?, false)
            }
            ProviderEnum::Deepseek(p) => {
                let mut builder = Self::build_request_builder(p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let tools_guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in tools_guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                builder = builder.stop_when(|_| true);
                let mut req = builder.build();
                (req.generate_text().await?, true)
            }
            ProviderEnum::Llama(p) => {
                let mut builder = Self::build_request_builder(p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let tools_guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in tools_guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                builder = builder.stop_when(|_| true);
                let mut req = builder.build();
                (req.generate_text().await?, true)
            }
            ProviderEnum::OpenAICompatible(p) => {
                let mut builder = Self::build_request_builder(p.clone(), messages, &self.config);
                if let Some(tool_list) = tools {
                    let tools_guard =
                        tool_list.tools.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    for tool in tools_guard.iter() {
                        builder = builder.with_tool(tool.clone());
                    }
                }
                builder = builder.stop_when(|_| true);
                let mut req = builder.build();
                (req.generate_text().await?, true)
            }
            ProviderEnum::AnthropicNative(client) => {
                return client
                    .generate_text(
                        &messages,
                        tools.as_ref(),
                        self.config.effective_max_tokens(),
                        self.config.temperature,
                    )
                    .await;
            }
            ProviderEnum::AnthropicCompatible(client) => {
                return client
                    .generate_text(
                        &messages,
                        tools.as_ref(),
                        self.config.effective_max_tokens(),
                        self.config.temperature,
                    )
                    .await;
            }
            ProviderEnum::ChatGpt(client) => {
                return client.generate_text(&messages, tools.as_ref()).await;
            }
        };

        Self::extract_tool_calls_from_response(
            response,
            input_includes_cached,
            &self.config.provider_type,
            &self.config.model,
        )
    }

    /// Extracts tool calls from the generation response.
    /// is_finished indicates whether the LLM has completed its generation
    /// and no further tool calls or text are expected from this turn.
    /// `input_includes_cached` is forwarded to `token_usage_from_aisdk` — see
    /// its doc comment for why this varies by provider.
    fn extract_tool_calls_from_response(
        response: aisdk::core::language_model::generate_text::GenerateTextResponse,
        input_includes_cached: bool,
        provider_type: &str,
        model: &str,
    ) -> DriftProviderResult<GenerateResponse> {
        // aisdk's `tool_calls()`/`tool_results()` aggregate across the WHOLE
        // message history, including the prior tool call we re-send when the
        // drift loop re-prompts. Scope to the last step so we only report what
        // THIS model turn produced — otherwise a plain-text follow-up response
        // would still surface the historical call and the loop would never end.
        let last_step = response.last_step();

        let mut replay_items: Vec<serde_json::Value> = Vec::new();
        let tool_calls: Vec<ToolCall> = last_step
            .as_ref()
            .and_then(|step| step.tool_calls())
            .map(|calls| {
                calls
                    .into_iter()
                    .map(|info| {
                        if let Some(extra) =
                            info.extensions.get::<ToolCallExtraContent>().value.clone()
                        {
                            replay_items.push(serde_json::json!({
                                "tool_call_id": info.tool.id,
                                "extra_content": extra,
                            }));
                        }
                        ToolCall {
                            name: info.tool.name,
                            arguments: info.input,
                            id: Some(info.tool.id),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        let tool_results: Vec<ToolResult> = last_step
            .as_ref()
            .and_then(|step| step.tool_results())
            .map(|results| {
                results
                    .into_iter()
                    .map(|info| {
                        let (content, is_error) = match info.output {
                            Ok(v) => (v, false),
                            Err(e) => (serde_json::Value::String(e.to_string()), true),
                        };
                        ToolResult {
                            name: info.tool.name,
                            content,
                            is_error,
                            id: Some(info.tool.id),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        let text = response.text().unwrap_or_default();
        let reasoning_content = response.reasoning_content();
        let is_finished = response.stop_reason().is_some();

        let aisdk_usage = response.usage();
        let usage = Some(token_usage_from_aisdk(&aisdk_usage, input_includes_cached));

        Ok(GenerateResponse {
            provider_replay: build_tool_call_extra_content_replay(
                provider_type,
                model,
                replay_items,
            ),
            text,
            tool_calls,
            tool_results,
            is_finished,
            truncated: false,
            reasoning_content,
            usage,
            model_used: None,
        })
    }

    /// Builds a LanguageModelRequest builder with common configuration.
    fn build_request_builder<M: LanguageModel>(
        model: M,
        messages: Messages,
        config: &DriftProviderConfig,
    ) -> aisdk::core::language_model::request::LanguageModelRequestBuilder<
        M,
        aisdk::core::language_model::request::OptionsStage,
    > {
        use aisdk::core::LanguageModelRequest;

        let mut messages = messages;
        inject_tool_call_extra_content(&mut messages, &config.provider_type, &config.model);

        let mut builder = LanguageModelRequest::builder().model(model).messages(messages);

        if let Some(max_tokens) = config.effective_max_tokens() {
            builder.max_output_tokens = Some(max_tokens);
        }

        if let Some(temp) = config.temperature {
            builder.temperature = Some((temp * 100.0) as u32);
        }

        if let Some(profile) = thinking::profile(config)
            && let Some(level) = profile.selected(config.reasoning_effort.as_deref())
        {
            if profile.omit_temperature(&level) {
                builder.temperature = None;
            }
            builder = builder.body(profile.body(&level, config.effective_max_tokens()));
        }

        builder
    }

    /// Drains an aisdk stream, forwarding text/reasoning deltas to `sink` while
    /// accumulating the final `GenerateResponse`. Tool calls that aisdk
    /// executes inline during streaming are captured: `ToolCallAvailable` ->
    /// `tool_calls`, `ToolCallEnd` -> `tool_results` (so the ACP loop reuses
    /// them instead of re-executing).
    async fn drain_stream(
        stream: &mut aisdk::core::language_model::LanguageModelStream,
        sink: &tokio::sync::mpsc::UnboundedSender<StreamDelta>,
        provider_type: &str,
        model: &str,
    ) -> DriftProviderResult<GenerateResponse> {
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut tool_results: Vec<ToolResult> = Vec::new();
        let mut replay_items: Vec<serde_json::Value> = Vec::new();
        let mut failure: Option<(String, Option<reqwest::StatusCode>)> = None;

        // Gemini's OpenAI endpoint can accept a request and then go silent.
        // The SDK opens the HTTP connection on a worker, so the first next()
        // includes waiting for headers. Time only the provider, never an
        // inline tool or a human approval, and allow long active streams.
        const GEMINI_IDLE_SECS: u64 = 90;
        let gemini = provider_type.eq_ignore_ascii_case("openai-compatible")
            && model.rsplit('/').next().is_some_and(|m| m.starts_with("gemini-"));
        let mut in_tool = false;
        let window = std::time::Duration::from_secs(GEMINI_IDLE_SECS);
        let mut deadline = tokio::time::Instant::now() + window;
        loop {
            let next = if gemini && !in_tool {
                tokio::time::timeout_at(deadline, stream.next()).await.map_err(|_| {
                    DriftProviderError::StreamIdle {
                        model: model.into(),
                        seconds: GEMINI_IDLE_SECS,
                    }
                })?
            } else {
                stream.next().await
            };
            let Some(chunk) = next else { break };
            use LanguageModelStreamChunkType as Chunk;
            let progress = match &chunk {
                Chunk::TextDelta(t)
                | Chunk::ReasoningDelta(t)
                | Chunk::ToolCallDelta { delta: t, .. } => !t.is_empty(),
                Chunk::ToolCallStart(_) | Chunk::ToolCallEnd(_) => true,
                _ => false,
            };
            if gemini && progress {
                deadline = tokio::time::Instant::now() + window;
            }
            match chunk {
                LanguageModelStreamChunkType::TextDelta(t) => {
                    let _ = sink.send(StreamDelta::Text(t.clone()));
                    text.push_str(&t);
                }
                LanguageModelStreamChunkType::ReasoningDelta(r) => {
                    let _ = sink.send(StreamDelta::Reasoning(r.clone()));
                    reasoning.push_str(&r);
                }
                // Tool-only turns can make progress for a long time before
                // emitting text. Keep the inactivity timer informed.
                LanguageModelStreamChunkType::ToolCallStart(_)
                | LanguageModelStreamChunkType::ToolCallDelta { .. } => {
                    let _ = sink.send(StreamDelta::Activity);
                }
                LanguageModelStreamChunkType::ToolCallAvailable(info) => {
                    in_tool = true;
                    if let Some(extra) = info.extensions.get::<ToolCallExtraContent>().value.clone()
                    {
                        replay_items.push(serde_json::json!({
                            "tool_call_id": info.tool.id,
                            "extra_content": extra,
                        }));
                    }
                    tool_calls.push(ToolCall {
                        name: info.tool.name,
                        arguments: info.input,
                        id: Some(info.tool.id),
                    });
                }
                LanguageModelStreamChunkType::ToolCallEnd(info) => {
                    in_tool = false;
                    let (content, is_error) = match info.output {
                        Ok(v) => (v, false),
                        Err(e) => (serde_json::Value::String(e.to_string()), true),
                    };
                    tool_results.push(ToolResult {
                        name: info.tool.name,
                        content,
                        is_error,
                        id: Some(info.tool.id),
                    });
                }
                LanguageModelStreamChunkType::Failed { message, status_code } => {
                    failure = Some((message, status_code));
                    break;
                }
                _ => {}
            }
        }

        // Preserve the failure's HTTP status (when it had one) as a
        // structured `ApiError` rather than flattening it into a plain
        // string: `http_status`/`is_rate_limited`/`is_transient` all key off
        // the structured variant, so a stringified mid-stream rejection
        // (e.g. DeepSeek's occasional bodyless 400 on the SSE endpoint) was
        // previously invisible to every retry path and surfaced to the user
        // as a hard turn failure.
        if let Some((message, status_code)) = failure {
            return Err(match status_code {
                Some(status) => DriftProviderError::AiSdkError(AiSdkError::ApiError {
                    details: format!("streaming failed: {message}"),
                    status_code: Some(status),
                }),
                None => {
                    DriftProviderError::InitializationError(format!("streaming failed: {message}"))
                }
            });
        }

        Ok(GenerateResponse {
            provider_replay: build_tool_call_extra_content_replay(
                provider_type,
                model,
                replay_items,
            ),
            text,
            tool_calls,
            tool_results,
            // No remaining tool calls => the turn is complete.
            is_finished: true,
            truncated: false,
            reasoning_content: (!reasoning.is_empty()).then_some(reasoning),
            usage: None,
            model_used: None,
        })
    }

    /// Convenience method to stream text from messages.
    pub async fn stream_text(
        &mut self,
        messages: Messages,
    ) -> DriftProviderResult<Pin<Box<dyn Stream<Item = Result<String, DriftProviderError>> + Send>>>
    {
        let response = match &mut self.provider {
            ProviderEnum::OpenAI(p) => {
                let builder = Self::build_request_builder(p.clone(), messages, &self.config);
                let mut req = builder.build();
                req.stream_text().await?
            }
            ProviderEnum::Anthropic(p) => {
                let builder = Self::build_request_builder(p.clone(), messages, &self.config);
                let mut req = builder.build();
                req.stream_text().await?
            }
            ProviderEnum::Deepseek(p) => {
                let builder = Self::build_request_builder(p.clone(), messages, &self.config);
                let mut req = builder.build();
                req.stream_text().await?
            }
            ProviderEnum::Llama(p) => {
                let builder = Self::build_request_builder(p.clone(), messages, &self.config);
                let mut req = builder.build();
                req.stream_text().await?
            }
            ProviderEnum::OpenAICompatible(p) => {
                let builder = Self::build_request_builder(p.clone(), messages, &self.config);
                let mut req = builder.build();
                req.stream_text().await?
            }
            ProviderEnum::AnthropicNative(client) => {
                return client
                    .stream_text(
                        &messages,
                        None,
                        self.config.effective_max_tokens(),
                        self.config.temperature,
                    )
                    .await;
            }
            ProviderEnum::AnthropicCompatible(client) => {
                return client
                    .stream_text(
                        &messages,
                        None,
                        self.config.effective_max_tokens(),
                        self.config.temperature,
                    )
                    .await;
            }
            ProviderEnum::ChatGpt(client) => {
                // No raw-SSE passthrough client of its own (unlike the
                // Anthropic clients' `stream_text`): reuse the structured
                // streaming path and forward only the text deltas it sends
                // to a sink, which is the same shape `stream_text`'s
                // callers expect from this method.
                let client = client.clone();
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let messages = messages.clone();
                tokio::spawn(async move {
                    let _ = client.generate_text_with_tools_streaming(&messages, None, tx).await;
                });
                let stream = futures::stream::poll_fn(move |cx| rx.poll_recv(cx)).filter_map(
                    |delta| async move {
                        match delta {
                            StreamDelta::Text(t) => Some(Ok(t)),
                            StreamDelta::Reasoning(_) | StreamDelta::Activity => None,
                        }
                    },
                );
                return Ok(Box::pin(stream));
            }
        };

        let mapped_stream = response.stream.map(|chunk| match chunk {
            LanguageModelStreamChunkType::TextStart => {
                Ok(serde_json::json!({ "type": "start_chunk" }).to_string())
            }
            LanguageModelStreamChunkType::TextDelta(t) => Ok(t),
            LanguageModelStreamChunkType::TextEnd => {
                Ok(serde_json::json!({ "type": "end_chunk" }).to_string())
            }
            LanguageModelStreamChunkType::ReasoningStart => {
                Ok(serde_json::json!({ "type": "reasoning_start" }).to_string())
            }
            LanguageModelStreamChunkType::ReasoningDelta(_r) => {
                Ok(serde_json::json!({ "type": "reasoning_chunk" }).to_string())
            }
            LanguageModelStreamChunkType::ReasoningEnd => {
                Ok(serde_json::json!({ "type": "reasoning_end" }).to_string())
            }
            LanguageModelStreamChunkType::ToolCallStart(_) => {
                Ok(serde_json::json!({ "type": "tool_call_chunk" }).to_string())
            }
            LanguageModelStreamChunkType::ToolCallDelta { .. } => {
                Ok(serde_json::json!({ "type": "tool_call_chunk" }).to_string())
            }
            LanguageModelStreamChunkType::ToolCallAvailable(_) => {
                Ok(serde_json::json!({ "type": "tool_call_available" }).to_string())
            }
            LanguageModelStreamChunkType::ToolCallEnd(_) => {
                Ok(serde_json::json!({ "type": "tool_call_end" }).to_string())
            }
            LanguageModelStreamChunkType::Failed { .. } => {
                Ok(serde_json::json!({ "type": "failed_chunk" }).to_string())
            }
            LanguageModelStreamChunkType::Incomplete(_) => {
                Ok(serde_json::json!({ "type": "incomplete_chunk" }).to_string())
            }
            LanguageModelStreamChunkType::NotSupported(_) => {
                Ok(serde_json::json!({ "type": "not_supported_chunk" }).to_string())
            }
        });

        Ok(Box::pin(mapped_stream))
    }
}

// ============================================================================
// Section: Provider Registry
// ============================================================================

/// A registry for managing multiple DriftProvider instances.
#[derive(Debug, Default, Clone)]
pub struct ProviderRegistry {
    providers: HashMap<String, DriftProvider>,
}

impl ProviderRegistry {
    /// Creates a new empty ProviderRegistry.
    pub fn new() -> Self {
        Self { providers: HashMap::new() }
    }

    /// Registers a provider with the given name.
    pub fn register(&mut self, name: impl Into<String>, provider: DriftProvider) {
        self.providers.insert(name.into(), provider);
    }

    /// Gets a provider by name.
    pub fn get(&self, name: &str) -> Option<&DriftProvider> {
        self.providers.get(name)
    }

    /// Gets a mutable provider by name.
    pub fn get_mut(&mut self, name: &str) -> Option<&mut DriftProvider> {
        self.providers.get_mut(name)
    }

    /// Lists all registered provider names.
    pub fn list(&self) -> Vec<String> {
        self.providers.keys().cloned().collect()
    }

    /// Removes a provider from the registry.
    pub fn remove(&mut self, name: &str) -> Option<DriftProvider> {
        self.providers.remove(name)
    }

    /// Returns the number of registered providers.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// Returns true if the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// Creates and registers a provider from a config.
    pub fn register_from_config(
        &mut self,
        name: impl Into<String>,
        config: DriftProviderConfig,
    ) -> DriftProviderResult<()> {
        let provider = DriftProvider::new(config)?;
        self.register(name, provider);
        Ok(())
    }
}

// ============================================================================
// Section: Legacy Backward Compatibility
// ============================================================================

/// Legacy error type for backward compatibility.
pub type ProviderError = DriftProviderError;

/// Legacy config type for backward compatibility.
pub type ProviderConfig = DriftProviderConfig;

/// Legacy factory for backward compatibility.
pub struct ProviderFactory;

impl ProviderFactory {
    /// Creates a new ProviderClient from a config (legacy API).
    pub async fn create(config: &ProviderConfig) -> Result<ProviderClient, ProviderError> {
        let provider = DriftProvider::new(config.clone())?;
        Ok(ProviderClient { inner: provider })
    }
}

/// Legacy client wrapper for backward compatibility.
pub struct ProviderClient {
    inner: DriftProvider,
}

impl ProviderClient {
    /// Creates a new ProviderClient (legacy API).
    pub fn new(config: &ProviderConfig) -> DriftProviderResult<Self> {
        Ok(Self { inner: DriftProvider::new(config.clone())? })
    }

    /// Returns the config (legacy API).
    pub fn config(&self) -> &ProviderConfig {
        self.inner.config()
    }
}

// ============================================================================
// Section: Tests
// ============================================================================

/// A URL as it may be logged: a proxy URL can hold a user name and a password.
pub(crate) fn without_login(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) if u.has_host() => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.to_string()
        }
        _ => "(set, but not a URL)".to_string(),
    }
}

#[cfg(test)]
mod without_login_tests {
    use super::without_login;

    #[test]
    fn a_logged_url_has_no_login() {
        assert_eq!(without_login("http://user:pw@127.0.0.1:1080"), "http://127.0.0.1:1080/");
        assert!(!without_login("user:pw@127.0.0.1:1080").contains("pw"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drift_core::SessionContext;

    // ========================================================================
    // HotSwapProvider Tests
    // ========================================================================

    fn mock_shared(text: &str) -> SharedProvider {
        let mock = MockProvider::new(vec![GenerateResponse {
            text: text.to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }]);
        Arc::new(Mutex::new(mock))
    }

    #[tokio::test]
    async fn hot_swap_delegates_to_current_provider() {
        let mut wrapper = HotSwapProvider::new(mock_shared("first"));
        let resp = wrapper.generate_text(Messages::new()).await.unwrap();
        assert_eq!(resp.text, "first");
    }

    #[tokio::test]
    async fn hot_swap_replaces_provider_for_next_generation() {
        let mut wrapper = HotSwapProvider::new(mock_shared("before"));
        wrapper.swap(mock_shared("after")).unwrap();
        let resp = wrapper.generate_text(Messages::new()).await.unwrap();
        assert_eq!(resp.text, "after");
    }

    #[tokio::test]
    async fn hot_swap_keeps_prior_handle_usable() {
        // An in-flight turn holds its own Arc clone of the previous provider:
        // swapping must not invalidate it.
        let before = mock_shared("before");
        let wrapper = HotSwapProvider::new(before.clone());
        wrapper.swap(mock_shared("after")).unwrap();
        let resp = before.lock().await.generate_text(Messages::new()).await.unwrap();
        assert_eq!(resp.text, "before");
    }

    #[test]
    fn plain_provider_is_not_swappable() {
        let mock = MockProvider::new(vec![]);
        assert!(mock.swap(mock_shared("x")).is_err());
    }

    // ========================================================================
    // snapshot / acquire_generator Tests
    // ========================================================================

    /// Unlike `MockProvider`, this one supports `snapshot`.
    #[derive(Clone)]
    struct SnapshotMock(&'static str);

    #[async_trait::async_trait]
    impl TextGenerator for SnapshotMock {
        async fn generate_text(&mut self, _m: Messages) -> DriftProviderResult<GenerateResponse> {
            Ok(GenerateResponse { text: self.0.to_string(), ..Default::default() })
        }

        async fn generate_text_with_tools(
            &mut self,
            m: Messages,
            _tools: Option<ToolList>,
        ) -> DriftProviderResult<GenerateResponse> {
            self.generate_text(m).await
        }

        async fn snapshot(&self) -> Option<Box<dyn TextGenerator>> {
            Some(Box::new(self.clone()))
        }
    }

    fn snapshot_shared(text: &'static str) -> SharedProvider {
        Arc::new(Mutex::new(SnapshotMock(text)))
    }

    #[tokio::test]
    async fn acquire_generator_releases_the_lock_when_the_provider_can_be_snapshotted() {
        let shared = snapshot_shared("copy");
        let mut handle = acquire_generator(&shared).await;
        assert!(shared.try_lock().is_ok(), "the shared mutex must be free while generating");
        assert_eq!(handle.generate_text(Messages::new()).await.unwrap().text, "copy");
    }

    #[tokio::test]
    async fn acquire_generator_keeps_the_lock_when_the_provider_cannot_be_snapshotted() {
        let shared = mock_shared("x");
        let handle = acquire_generator(&shared).await;
        assert!(shared.try_lock().is_err(), "an uncopyable provider stays locked for the call");
        drop(handle);
        assert!(shared.try_lock().is_ok(), "and is released when the handle is dropped");
    }

    #[tokio::test]
    async fn hot_swap_snapshot_frees_both_locks_and_ignores_later_swaps() {
        let inner = snapshot_shared("before");
        let outer: SharedProvider = Arc::new(Mutex::new(HotSwapProvider::new(inner.clone())));

        let mut in_flight = acquire_generator(&outer).await;
        assert!(outer.try_lock().is_ok(), "outer lock must be free");
        assert!(inner.try_lock().is_ok(), "inner lock must be free");

        // A swap while a generation is in flight leaves that generation alone...
        outer.lock().await.swap(snapshot_shared("after")).unwrap();
        assert_eq!(in_flight.generate_text(Messages::new()).await.unwrap().text, "before");

        // ...and the next one picks up the new provider.
        let mut next = acquire_generator(&outer).await;
        assert_eq!(next.generate_text(Messages::new()).await.unwrap().text, "after");
    }

    #[tokio::test]
    async fn hot_swap_over_an_uncopyable_provider_still_serializes() {
        let outer: SharedProvider = Arc::new(Mutex::new(HotSwapProvider::new(mock_shared("x"))));
        let handle = acquire_generator(&outer).await;
        assert!(outer.try_lock().is_err());
        drop(handle);
        assert!(outer.try_lock().is_ok());
    }

    #[tokio::test]
    async fn two_generations_on_one_snapshottable_provider_overlap() {
        // Both generations are in flight at once: neither can finish until the
        // other has started, which a lock held across the call would prevent.
        #[derive(Clone)]
        struct Rendezvous(Arc<tokio::sync::Barrier>);

        #[async_trait::async_trait]
        impl TextGenerator for Rendezvous {
            async fn generate_text(
                &mut self,
                _m: Messages,
            ) -> DriftProviderResult<GenerateResponse> {
                self.0.wait().await;
                Ok(GenerateResponse::default())
            }
            async fn generate_text_with_tools(
                &mut self,
                m: Messages,
                _tools: Option<ToolList>,
            ) -> DriftProviderResult<GenerateResponse> {
                self.generate_text(m).await
            }
            async fn snapshot(&self) -> Option<Box<dyn TextGenerator>> {
                Some(Box::new(self.clone()))
            }
        }

        let shared: SharedProvider = Arc::new(Mutex::new(HotSwapProvider::new(Arc::new(
            Mutex::new(Rendezvous(Arc::new(tokio::sync::Barrier::new(2)))),
        ))));
        let one = async {
            let mut g = acquire_generator(&shared).await;
            g.generate_text(Messages::new()).await
        };
        let two = async {
            let mut g = acquire_generator(&shared).await;
            g.generate_text(Messages::new()).await
        };
        let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(one, two)
        })
        .await
        .expect("generations were serialized");
        assert!(a.is_ok() && b.is_ok());
    }

    #[tokio::test]
    async fn drift_provider_can_be_snapshotted() {
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("sk-test");
        let provider = DriftProvider::new(config).unwrap();
        assert!(TextGenerator::snapshot(&provider).await.is_some());
    }

    // ========================================================================
    // custom_headers Tests
    // ========================================================================

    fn api_error(status: u16) -> DriftProviderError {
        DriftProviderError::AiSdkError(AiSdkError::ApiError {
            details: "x".into(),
            status_code: reqwest::StatusCode::from_u16(status).ok(),
        })
    }

    #[test]
    fn only_capacity_statuses_fall_back() {
        for status in [429u16, 408, 500, 502, 503, 504, 529] {
            assert!(should_fall_back(&api_error(status)), "{status}");
        }
        for status in [400u16, 401, 403, 404, 409, 422] {
            assert!(!should_fall_back(&api_error(status)), "{status}");
        }
        let no_status = DriftProviderError::InitializationError("streaming failed: x".into());
        assert!(!should_fall_back(&no_status), "a failure with no HTTP status is not a rejection");
    }

    #[test]
    fn a_failure_after_the_client_saw_output_never_falls_back_whatever_its_status() {
        assert!(may_fall_back(&api_error(429), false));
        assert!(!may_fall_back(&api_error(429), true), "output already shown");
        assert!(!may_fall_back(&api_error(503), true));
        assert!(!may_fall_back(&api_error(401), false));
    }

    #[test]
    fn with_custom_headers_roundtrips_into_config() {
        let headers = HashMap::from([
            ("X-Agent-Id".to_string(), "agent-1".to_string()),
            ("X-Custom".to_string(), "deepseek".to_string()),
        ]);
        let config = DriftProviderConfig::new("deepseek", "deepseek-chat")
            .with_api_key("sk-test")
            .with_custom_headers(headers.clone());
        assert_eq!(config.custom_headers, headers);
        // Serde round-trip keeps the map (and skips it when empty).
        let json = serde_json::to_string(&config).unwrap();
        let back: DriftProviderConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back.custom_headers, headers);
        let empty = DriftProviderConfig::new("deepseek", "deepseek-chat");
        assert!(!serde_json::to_string(&empty).unwrap().contains("custom_headers"));
    }

    #[test]
    fn custom_headers_reach_anthropic_compat_client() {
        let headers = HashMap::from([("X-Agent-Id".to_string(), "agent-1".to_string())]);
        let config = DriftProviderConfig::new("anthropic-compatible", "claude-x")
            .with_api_key("sk-test")
            .with_base_url("https://api.example.com")
            .with_custom_headers(headers.clone());
        let provider = DriftProvider::new(config).unwrap();
        let ProviderEnum::AnthropicCompatible(client) = &provider.provider else {
            panic!("expected anthropic-compatible provider");
        };
        assert_eq!(client.custom_headers, headers);
    }

    #[test]
    fn custom_headers_reach_anthropic_native_client() {
        let headers = HashMap::from([("X-Agent-Id".to_string(), "agent-1".to_string())]);
        let config = DriftProviderConfig::new("anthropic", "claude-x")
            .with_api_key("sk-test")
            .with_auth_type("bearer")
            .with_custom_headers(headers.clone());
        let provider = DriftProvider::new(config).unwrap();
        let ProviderEnum::AnthropicNative(client) = &provider.provider else {
            panic!("expected anthropic native provider");
        };
        assert_eq!(client.custom_headers, headers);
    }

    #[test]
    fn concurrency_key_reaches_anthropic_native_client() {
        let config = DriftProviderConfig::new("anthropic", "claude-x")
            .with_api_key("sk-test")
            .with_auth_type("bearer")
            .with_concurrency("shared-account-a", 2);
        let provider = DriftProvider::new(config).unwrap();
        let ProviderEnum::AnthropicNative(client) = &provider.provider else {
            panic!("expected anthropic native provider");
        };
        assert_eq!(client.concurrency_key.as_deref(), Some("shared-account-a"));
        assert_eq!(client.max_concurrency, 2);
    }

    #[test]
    fn concurrency_key_defaults_to_none_on_anthropic_native_client() {
        let config = DriftProviderConfig::new("anthropic", "claude-x")
            .with_api_key("sk-test")
            .with_auth_type("bearer");
        let provider = DriftProvider::new(config).unwrap();
        let ProviderEnum::AnthropicNative(client) = &provider.provider else {
            panic!("expected anthropic native provider");
        };
        assert_eq!(client.concurrency_key, None);
    }

    // ========================================================================
    // Anthropic auth-type auto-detection tests
    // ========================================================================

    #[test]
    fn looks_like_anthropic_oauth_token_recognizes_the_documented_prefix() {
        assert!(looks_like_anthropic_oauth_token("sk-ant-oat01-abc123"));
        assert!(!looks_like_anthropic_oauth_token("sk-ant-api03-abc123"));
        assert!(!looks_like_anthropic_oauth_token(""));
        assert!(!looks_like_anthropic_oauth_token("sk-proj-openai-key"));
        // A prefix match is not enough on its own if it isn't anchored at
        // the start -- a key that merely *contains* the OAuth prefix later
        // in the string must not be treated as an OAuth token.
        assert!(!looks_like_anthropic_oauth_token("something-sk-ant-oat01"));
    }

    #[test]
    fn effective_anthropic_auth_type_detects_bearer_from_an_oauth_shaped_key_when_unset() {
        assert_eq!(
            effective_anthropic_auth_type(None, "sk-ant-oat01-abc123"),
            Some("bearer".to_string())
        );
    }

    #[test]
    fn effective_anthropic_auth_type_defaults_to_none_for_a_plain_api_key_when_unset() {
        // `None` here means "no override" -- the caller's own default
        // (`x-api-key`) applies, exactly as before this feature existed.
        assert_eq!(effective_anthropic_auth_type(None, "sk-ant-api03-abc123"), None);
    }

    #[test]
    fn effective_anthropic_auth_type_explicit_value_always_wins_over_detection() {
        // Explicit "api-key" against an OAuth-shaped token: the user's
        // explicit choice must never be silently overridden by detection.
        assert_eq!(
            effective_anthropic_auth_type(Some("api-key"), "sk-ant-oat01-abc123"),
            Some("api-key".to_string())
        );
        // Explicit "bearer" against a plain API key: also honored as given.
        assert_eq!(
            effective_anthropic_auth_type(Some("bearer"), "sk-ant-api03-abc123"),
            Some("bearer".to_string())
        );
    }

    #[test]
    fn anthropic_provider_auto_detects_native_bearer_client_from_an_oauth_shaped_key() {
        // No `auth_type` set at all -- detection alone must route this to
        // the native (bearer) client based on the key's shape.
        let config = DriftProviderConfig::new("anthropic", "claude-x")
            .with_api_key("sk-ant-oat01-detect-me");
        let provider = DriftProvider::new(config).unwrap();
        assert!(
            matches!(provider.provider, ProviderEnum::AnthropicNative(_)),
            "an OAuth-shaped api_key with no auth_type must auto-select the native bearer client"
        );
    }

    #[test]
    fn anthropic_provider_still_defaults_to_the_regular_client_for_a_plain_api_key() {
        let config =
            DriftProviderConfig::new("anthropic", "claude-x").with_api_key("sk-ant-api03-plain");
        let provider = DriftProvider::new(config).unwrap();
        assert!(
            matches!(provider.provider, ProviderEnum::Anthropic(_)),
            "a plain (non-OAuth-shaped) api_key with no auth_type must keep using x-api-key"
        );
    }

    #[test]
    fn anthropic_provider_explicit_auth_type_overrides_detection_in_either_direction() {
        // Explicit "api-key" against an OAuth-shaped token forces the
        // regular (x-api-key) client despite the key's shape.
        let config = DriftProviderConfig::new("anthropic", "claude-x")
            .with_api_key("sk-ant-oat01-forced-api-key")
            .with_auth_type("api-key");
        let provider = DriftProvider::new(config).unwrap();
        assert!(
            matches!(provider.provider, ProviderEnum::Anthropic(_)),
            "an explicit auth_type: api-key must override OAuth-shaped-key detection"
        );

        // Explicit "bearer" against a plain-looking key forces the native
        // client despite the key's shape (pre-existing behavior, unchanged).
        let config = DriftProviderConfig::new("anthropic", "claude-x")
            .with_api_key("sk-ant-api03-forced-bearer")
            .with_auth_type("bearer");
        let provider = DriftProvider::new(config).unwrap();
        assert!(
            matches!(provider.provider, ProviderEnum::AnthropicNative(_)),
            "an explicit auth_type: bearer must still route to the native client"
        );
    }

    #[test]
    fn anthropic_compatible_client_auto_detects_bearer_auth_from_an_oauth_shaped_key() {
        let config = DriftProviderConfig::new("anthropic-compatible", "claude-x")
            .with_api_key("sk-ant-oat01-compat-detect")
            .with_base_url("https://api.example.com");
        let provider = DriftProvider::new(config).unwrap();
        let ProviderEnum::AnthropicCompatible(client) = &provider.provider else {
            panic!("expected anthropic-compatible provider");
        };
        assert_eq!(client.auth_type.as_deref(), Some("bearer"));
    }

    #[test]
    fn anthropic_compatible_client_defaults_to_no_auth_type_override_for_a_plain_key() {
        let config = DriftProviderConfig::new("anthropic-compatible", "claude-x")
            .with_api_key("sk-ant-api03-compat-plain")
            .with_base_url("https://api.example.com");
        let provider = DriftProvider::new(config).unwrap();
        let ProviderEnum::AnthropicCompatible(client) = &provider.provider else {
            panic!("expected anthropic-compatible provider");
        };
        assert_eq!(
            client.auth_type, None,
            "a plain api_key with no auth_type must leave auth_type unset (x-api-key default)"
        );
    }

    #[test]
    fn anthropic_compatible_client_explicit_auth_type_overrides_detection() {
        let config = DriftProviderConfig::new("anthropic-compatible", "claude-x")
            .with_api_key("sk-ant-oat01-compat-forced")
            .with_base_url("https://api.example.com")
            .with_auth_type("api-key");
        let provider = DriftProvider::new(config).unwrap();
        let ProviderEnum::AnthropicCompatible(client) = &provider.provider else {
            panic!("expected anthropic-compatible provider");
        };
        assert_eq!(client.auth_type.as_deref(), Some("api-key"));
    }

    // ========================================================================
    // is_context_overflow Tests
    // ========================================================================

    #[test]
    fn context_overflow_detects_aisdk_apierror_400_with_phrase() {
        let err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "This model's maximum context length is 128000 tokens".to_string(),
            status_code: Some(reqwest::StatusCode::BAD_REQUEST),
        });
        assert!(is_context_overflow(&err));
    }

    #[test]
    fn context_overflow_ignores_400_without_phrase() {
        let err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "invalid api key".to_string(),
            status_code: Some(reqwest::StatusCode::BAD_REQUEST),
        });
        assert!(!is_context_overflow(&err));
    }

    #[test]
    fn context_overflow_ignores_500_with_phrase() {
        let err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "context length exceeded".to_string(),
            status_code: Some(reqwest::StatusCode::INTERNAL_SERVER_ERROR),
        });
        assert!(!is_context_overflow(&err));
    }

    #[test]
    fn context_overflow_detects_anthropic_compat_string_form() {
        let err = DriftProviderError::InitializationError(
            "API error: 400 Bad Request - {\"error\":{\"message\":\"prompt is too long: 250000 tokens\"}}".to_string(),
        );
        assert!(is_context_overflow(&err));
    }

    #[test]
    fn transient_detects_gateway_and_timeout_statuses() {
        for status in [
            reqwest::StatusCode::REQUEST_TIMEOUT,
            reqwest::StatusCode::CONFLICT,
            reqwest::StatusCode::BAD_GATEWAY,
            reqwest::StatusCode::SERVICE_UNAVAILABLE,
            reqwest::StatusCode::GATEWAY_TIMEOUT,
        ] {
            let err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
                details: String::new(),
                status_code: Some(status),
            });
            assert!(is_transient(&err), "{status} must be transient");
        }
    }

    #[test]
    fn transient_detects_a_bodyless_mid_stream_400() {
        // Regression: DeepSeek occasionally fails an already-established SSE
        // stream with a bodyless 400. It reached the user as a hard turn
        // failure because no retry path recognized it.
        let err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "streaming failed: Invalid status code: 400 Bad Request".to_string(),
            status_code: Some(reqwest::StatusCode::BAD_REQUEST),
        });
        assert!(is_transient(&err));
    }

    #[test]
    fn transient_excludes_a_plain_400_and_429() {
        // A non-streaming 400 is the malformed-request signal: permanent.
        let plain_400 = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "invalid tool schema".to_string(),
            status_code: Some(reqwest::StatusCode::BAD_REQUEST),
        });
        assert!(!is_transient(&plain_400));

        // 429 has its own dedicated backoff path, not this one.
        let rate_limited = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "slow down".to_string(),
            status_code: Some(reqwest::StatusCode::TOO_MANY_REQUESTS),
        });
        assert!(!is_transient(&rate_limited));
        assert!(is_rate_limited(&rate_limited));
    }

    #[test]
    fn transient_false_for_errors_without_a_status() {
        assert!(!is_transient(&DriftProviderError::ProviderNotFound("x".into())));
        assert!(!is_transient(&DriftProviderError::InitializationError(
            "streaming failed: connection reset".into()
        )));
    }

    #[test]
    fn transient_detects_a_statusless_body_read_failure() {
        // Regression: aisdk's own `retry_request` (used by all
        // `openai_compatible`-shaped providers, including DeepSeek) fails
        // with `status_code: None` when `resp.text().await` itself errors
        // on an already-established response (a dropped/truncated
        // connection or corrupted chunked encoding mid-body) -- observed in
        // practice as `API error: None - Failed to read response: error
        // decoding response body`, which previously fell straight through
        // `is_transient`'s early `None`-status return and killed an
        // in-progress delegation on a one-off network blip instead of being
        // retried.
        let err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "Failed to read response: error decoding response body".to_string(),
            status_code: None,
        });
        assert!(is_transient(&err));
    }

    #[test]
    fn transient_excludes_a_statusless_error_with_an_unrelated_message() {
        // The body-read-failure carve-out is narrow: it must not swallow
        // every statusless `ApiError` as transient, only the specific
        // "Failed to read response: ..." shape aisdk actually produces for
        // this case.
        let err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "some other statusless failure".to_string(),
            status_code: None,
        });
        assert!(!is_transient(&err));
    }

    #[test]
    fn transient_detects_a_stream_ended_without_terminal_event_failure() {
        // Regression: `reqwest_eventsource::Error::StreamEnded` -- the SSE
        // connection closed before a terminal event ([DONE], a
        // response.completed event, or an explicit error event) ever
        // arrived -- has no HTTP status of its own, so `drain_stream` wraps
        // it as `DriftProviderError::InitializationError`, not
        // `AiSdkError::ApiError`. Observed in practice as "Provider error:
        // Provider initialization failed: streaming failed: API error:
        // None - Stream ended", which previously fell straight through
        // `is_transient` (the `None`-status branch only ever checked
        // `is_body_read_failure`, which only matches the `ApiError`
        // variant) and hard-failed the turn instead of being retried like
        // the equally-transient body-read-failure case.
        let err = DriftProviderError::InitializationError(
            "streaming failed: API error: None - Stream ended".to_string(),
        );
        assert!(is_transient(&err));
    }

    #[test]
    fn transient_excludes_an_initialization_error_with_an_unrelated_message() {
        // The stream-ended carve-out is narrow: it must not swallow every
        // `InitializationError` as transient -- most (e.g. a genuinely
        // missing config field) are permanent configuration problems, not
        // retryable network hiccups.
        let err = DriftProviderError::InitializationError(
            "api_key (or OPENAI_API_KEY environment variable)".to_string(),
        );
        assert!(!is_transient(&err));
    }

    #[test]
    fn context_overflow_false_for_unrelated_errors() {
        assert!(!is_context_overflow(&DriftProviderError::ProviderNotFound("x".into())));
        assert!(!is_context_overflow(&DriftProviderError::MissingConfigField("api_key".into())));
    }

    #[test]
    fn context_overflow_detects_a_413_regardless_of_message_wording() {
        // Regression test: a genuine 413 whose message doesn't match any of
        // CONTEXT_OVERFLOW_PHRASES (Anthropic's real wording here, "Request
        // exceeds the maximum size", previously fell through both the
        // status-text check -- which also required a phrase -- and the
        // phrase list, so this recoverable-via-compaction error was never
        // classified as one). A 413 status code alone is unambiguous.
        let err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "{\"error\":{\"type\":\"request_too_large\",\"message\":\"Request exceeds \
                       the maximum size\"}}"
                .to_string(),
            status_code: Some(reqwest::StatusCode::PAYLOAD_TOO_LARGE),
        });
        assert!(is_context_overflow(&err));
    }

    #[test]
    fn context_overflow_413_detected_even_with_an_empty_message() {
        let err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: String::new(),
            status_code: Some(reqwest::StatusCode::PAYLOAD_TOO_LARGE),
        });
        assert!(is_context_overflow(&err), "413 status alone must be sufficient");
    }

    // ========================================================================
    // http_status / is_rate_limited Tests
    // ========================================================================

    #[test]
    fn http_status_extracts_code_from_api_error() {
        let err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "rate limit exceeded".to_string(),
            status_code: Some(reqwest::StatusCode::TOO_MANY_REQUESTS),
        });
        assert_eq!(http_status(&err), Some(reqwest::StatusCode::TOO_MANY_REQUESTS));
    }

    #[test]
    fn http_status_none_for_non_http_errors() {
        assert_eq!(http_status(&DriftProviderError::InitializationError("boom".into())), None);
        assert_eq!(http_status(&DriftProviderError::ProviderNotFound("x".into())), None);
        let no_status = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "connection reset".to_string(),
            status_code: None,
        });
        assert_eq!(http_status(&no_status), None);
    }

    #[test]
    fn rate_limited_only_for_http_429() {
        let too_many = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "overloaded".to_string(),
            status_code: Some(reqwest::StatusCode::TOO_MANY_REQUESTS),
        });
        assert!(is_rate_limited(&too_many));

        // Same wording under a different status is NOT rate limiting: the
        // judgment is by status code, never by the body text.
        let server_err = DriftProviderError::AiSdkError(aisdk::error::Error::ApiError {
            details: "rate limit exceeded".to_string(),
            status_code: Some(reqwest::StatusCode::INTERNAL_SERVER_ERROR),
        });
        assert!(!is_rate_limited(&server_err));
        assert!(!is_rate_limited(&DriftProviderError::InitializationError(
            "429 too many requests".into()
        )));
    }

    // ========================================================================
    // DriftProviderConfig Tests
    // ========================================================================

    #[test]
    fn test_config_new() {
        let config = DriftProviderConfig::new("openai", "gpt-4o");
        assert_eq!(config.provider_type, "openai");
        assert_eq!(config.model, "gpt-4o");
        assert!(config.api_key.is_none());
        assert!(config.base_url.is_none());
        assert!(config.max_tokens.is_none());
        assert!(config.temperature.is_none());
    }

    #[test]
    fn test_config_builder_methods() {
        let config = DriftProviderConfig::new("anthropic", "claude-3-opus")
            .with_api_key("test-key")
            .with_base_url("https://api.example.com")
            .with_max_tokens(1000)
            .with_temperature(0.7);

        assert_eq!(config.provider_type, "anthropic");
        assert_eq!(config.model, "claude-3-opus");
        assert_eq!(config.api_key, Some("test-key".to_string()));
        assert_eq!(config.base_url, Some("https://api.example.com".to_string()));
        assert_eq!(config.max_tokens, Some(1000));
        assert_eq!(config.temperature, Some(0.7));
    }

    #[test]
    fn test_config_serialization() {
        let config = DriftProviderConfig::new("openai", "gpt-4o")
            .with_api_key("test-key")
            .with_temperature(0.5);

        let json = serde_json::to_string(&config).unwrap();
        let deserialized: DriftProviderConfig = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.provider_type, "openai");
        assert_eq!(deserialized.model, "gpt-4o");
        assert_eq!(deserialized.api_key, Some("test-key".to_string()));
        assert_eq!(deserialized.temperature, Some(0.5));
    }

    #[test]
    fn test_config_serialization_skip_none() {
        let config = DriftProviderConfig::new("openai", "gpt-4o");
        let json = serde_json::to_string(&config).unwrap();

        assert!(!json.contains("api_key"));
        assert!(!json.contains("base_url"));
        assert!(!json.contains("max_tokens"));
        assert!(!json.contains("temperature"));
    }

    #[test]
    fn test_effective_max_tokens_explicit_wins() {
        let config = DriftProviderConfig::new("anthropic", "claude-3-opus")
            .with_max_tokens(1000)
            .with_context_window(200_000);
        assert_eq!(config.effective_max_tokens(), Some(1000));
    }

    #[test]
    fn test_effective_max_tokens_derived_from_context_window() {
        // 1/8 of the window: 200_000 / 8 = 25_000.
        let config =
            DriftProviderConfig::new("anthropic", "claude-3-opus").with_context_window(200_000);
        assert_eq!(config.effective_max_tokens(), Some(25_000));
    }

    #[test]
    fn test_effective_max_tokens_derivation_is_clamped() {
        // Small window: 16_000 / 8 = 2_000, floored to 4_096.
        let config = DriftProviderConfig::new("openai", "gpt-4o-mini").with_context_window(16_000);
        assert_eq!(config.effective_max_tokens(), Some(4096));

        // Huge window: 1_000_000 / 8 = 125_000, capped at 32_768.
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_context_window(1_000_000);
        assert_eq!(config.effective_max_tokens(), Some(32_768));
    }

    #[test]
    fn test_effective_max_tokens_none_when_nothing_configured() {
        let config = DriftProviderConfig::new("openai", "gpt-4o");
        assert_eq!(config.effective_max_tokens(), None);
    }

    #[test]
    fn test_config_get_api_key_from_config() {
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("config-key");

        assert_eq!(config.get_api_key("OPENAI_API_KEY").unwrap(), "config-key");
    }

    #[test]
    fn test_config_get_api_key_missing() {
        let config = DriftProviderConfig::new("openai", "gpt-4o");
        let result = config.get_api_key("NONEXISTENT_ENV_VAR_12345");

        assert!(matches!(result, Err(DriftProviderError::MissingConfigField(_))));
    }

    // ========================================================================
    // DriftProvider Tests
    // ========================================================================

    #[test]
    fn test_provider_new_unsupported_type() {
        let config =
            DriftProviderConfig::new("unsupported-provider", "test-model").with_api_key("test-key");

        let result = DriftProvider::new(config);
        assert!(matches!(result, Err(DriftProviderError::UnsupportedProviderType(_))));
    }

    #[test]
    fn test_provider_new_missing_api_key() {
        let config = DriftProviderConfig::new("openai", "gpt-4o");
        let result = DriftProvider::new(config);
        assert!(matches!(result, Err(DriftProviderError::MissingConfigField(_))));
    }

    #[test]
    fn test_provider_clone() {
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let provider = DriftProvider::new(config).unwrap();
        let cloned = provider.clone();

        assert_eq!(provider.name(), cloned.name());
    }

    #[test]
    fn test_provider_debug() {
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let provider = DriftProvider::new(config).unwrap();

        let debug_str = format!("{:?}", provider);
        assert!(debug_str.contains("DriftProvider"));
        assert!(debug_str.contains("gpt-4o"));
    }

    #[test]
    fn test_provider_config_access() {
        let config = DriftProviderConfig::new("openai", "gpt-4o")
            .with_api_key("test-key")
            .with_temperature(0.8);
        let provider = DriftProvider::new(config.clone()).unwrap();

        assert_eq!(provider.config().provider_type, "openai");
        assert_eq!(provider.config().model, "gpt-4o");
        assert_eq!(provider.config().temperature, Some(0.8));
    }

    // ========================================================================
    // ProviderRegistry Tests
    // ========================================================================

    #[test]
    fn test_registry_new() {
        let registry = ProviderRegistry::new();
        assert!(registry.is_empty());
        assert_eq!(registry.len(), 0);
    }

    #[test]
    fn test_registry_register_and_get() {
        let mut registry = ProviderRegistry::new();
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let provider = DriftProvider::new(config).unwrap();

        registry.register("main", provider);
        assert_eq!(registry.len(), 1);
        assert!(!registry.is_empty());

        let retrieved = registry.get("main");
        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().config().model, "gpt-4o");
    }

    #[test]
    fn test_registry_get_nonexistent() {
        let registry = ProviderRegistry::new();
        assert!(registry.get("nonexistent").is_none());
    }

    #[test]
    fn test_registry_list() {
        let mut registry = ProviderRegistry::new();

        let config1 = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let provider1 = DriftProvider::new(config1).unwrap();
        registry.register("openai", provider1);

        let config2 =
            DriftProviderConfig::new("deepseek", "deepseek-chat").with_api_key("test-key");
        let provider2 = DriftProvider::new(config2).unwrap();
        registry.register("deepseek", provider2);

        let list = registry.list();
        assert_eq!(list.len(), 2);
        assert!(list.contains(&"openai".to_string()));
        assert!(list.contains(&"deepseek".to_string()));
    }

    #[test]
    fn test_registry_remove() {
        let mut registry = ProviderRegistry::new();
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let provider = DriftProvider::new(config).unwrap();

        registry.register("test", provider);
        assert_eq!(registry.len(), 1);

        let removed = registry.remove("test");
        assert!(removed.is_some());
        assert_eq!(registry.len(), 0);
        assert!(registry.is_empty());

        let removed_again = registry.remove("test");
        assert!(removed_again.is_none());
    }

    #[test]
    fn test_registry_get_mut() {
        let mut registry = ProviderRegistry::new();
        let config = DriftProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let provider = DriftProvider::new(config).unwrap();

        registry.register("test", provider);
        let retrieved = registry.get_mut("test");

        assert!(retrieved.is_some());
        assert_eq!(retrieved.unwrap().name(), "gpt-4o");
    }

    #[test]
    fn test_registry_default() {
        let registry: ProviderRegistry = Default::default();
        assert!(registry.is_empty());
    }

    // ========================================================================
    // Error Tests
    // ========================================================================

    #[test]
    fn test_error_display() {
        let error = DriftProviderError::ProviderNotFound("test-provider".to_string());
        assert!(error.to_string().contains("test-provider"));
    }

    #[test]
    fn test_error_unsupported_provider_display() {
        let error = DriftProviderError::UnsupportedProviderType("unknown".to_string());
        assert!(error.to_string().contains("unknown"));
    }

    // ========================================================================
    // Legacy Backward Compatibility Tests
    // ========================================================================

    #[test]
    fn test_legacy_config_alias() {
        let config: ProviderConfig = ProviderConfig::new("openai", "gpt-4o");
        assert_eq!(config.provider_type, "openai");
    }

    #[test]
    fn test_provider_client_new() {
        let config = ProviderConfig::new("openai", "gpt-4o").with_api_key("test-key");
        let client = ProviderClient::new(&config).unwrap();
        assert_eq!(client.config().model, "gpt-4o");
    }

    // ========================================================================
    // OpenAICompatible Tests
    // ========================================================================

    #[test]
    fn test_openaicompatible_missing_base_url() {
        let config =
            DriftProviderConfig::new("openai-compatible", "test-model").with_api_key("test-key");
        let result = DriftProvider::new(config);
        assert!(matches!(result, Err(DriftProviderError::MissingConfigField(_))));
    }

    // ========================================================================
    // Case Insensitivity Tests
    // ========================================================================

    #[test]
    fn test_provider_type_case_insensitive() {
        let config = DriftProviderConfig::new("OPENAI", "gpt-4o").with_api_key("test-key");
        let result = DriftProvider::new(config);
        assert!(result.is_ok());
        assert_eq!(result.unwrap().name(), "gpt-4o");
    }

    #[test]
    fn test_provider_type_mixed_case() {
        let config = DriftProviderConfig::new("Deepseek", "deepseek-chat").with_api_key("test-key");
        let result = DriftProvider::new(config);
        assert!(result.is_ok());
    }

    // ========================================================================
    // requires_reasoning_content Tests
    // ========================================================================

    #[test]
    fn default_requires_reasoning_content_is_true_only_for_deepseek_variants() {
        assert!(DriftProviderConfig::default_requires_reasoning_content("deepseek"));
        assert!(DriftProviderConfig::default_requires_reasoning_content("DeepSeek"));
        assert!(DriftProviderConfig::default_requires_reasoning_content("deepseek-chat"));
        assert!(DriftProviderConfig::default_requires_reasoning_content("my-deepseek-proxy"));
        assert!(!DriftProviderConfig::default_requires_reasoning_content("anthropic"));
        assert!(!DriftProviderConfig::default_requires_reasoning_content("openai"));
        assert!(!DriftProviderConfig::default_requires_reasoning_content("openai-compatible"));
        assert!(!DriftProviderConfig::default_requires_reasoning_content(""));
    }

    #[test]
    fn effective_requires_reasoning_content_falls_back_to_the_default_when_unset() {
        let deepseek = DriftProviderConfig::new("deepseek", "deepseek-chat");
        assert!(deepseek.effective_requires_reasoning_content());

        let openai = DriftProviderConfig::new("openai", "gpt-4o");
        assert!(!openai.effective_requires_reasoning_content());
    }

    #[test]
    fn effective_requires_reasoning_content_explicit_override_always_wins() {
        // Force-enable on a provider whose default is false.
        let forced_on =
            DriftProviderConfig::new("openai", "gpt-4o").with_requires_reasoning_content(true);
        assert!(forced_on.effective_requires_reasoning_content());

        // Force-disable on DeepSeek, whose default is true.
        let forced_off = DriftProviderConfig::new("deepseek", "deepseek-chat")
            .with_requires_reasoning_content(false);
        assert!(!forced_off.effective_requires_reasoning_content());
    }

    // ========================================================================
    // Tool Call Types Tests
    // ========================================================================

    #[test]
    fn test_tool_call_serialization() {
        let tool_call = ToolCall {
            name: "file_read".to_string(),
            arguments: serde_json::json!({ "path": "/tmp/test.txt" }),
            id: Some("call-123".to_string()),
        };

        let json = serde_json::to_string(&tool_call).unwrap();
        let deserialized: ToolCall = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.name, "file_read");
        assert_eq!(deserialized.arguments["path"], "/tmp/test.txt");
        assert_eq!(deserialized.id, Some("call-123".to_string()));
    }

    #[test]
    fn test_tool_result_serialization() {
        let tool_result = ToolResult {
            name: "file_read".to_string(),
            content: serde_json::json!({ "content": "hello world" }),
            is_error: false,
            id: Some("call-123".to_string()),
        };

        let json = serde_json::to_string(&tool_result).unwrap();
        let deserialized: ToolResult = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.name, "file_read");
        assert_eq!(deserialized.content["content"], "hello world");
        assert!(!deserialized.is_error);
    }

    #[test]
    fn test_generate_response_serialization() {
        let response = GenerateResponse {
            text: "I'll read the file.".to_string(),
            tool_calls: vec![ToolCall {
                name: "file_read".to_string(),
                arguments: serde_json::json!({ "path": "/tmp/test.txt" }),
                id: Some("call-1".to_string()),
            }],
            is_finished: false,
            ..Default::default()
        };

        let json = serde_json::to_string(&response).unwrap();
        let deserialized: GenerateResponse = serde_json::from_str(&json).unwrap();

        assert_eq!(deserialized.text, "I'll read the file.");
        assert_eq!(deserialized.tool_calls.len(), 1);
        assert!(!deserialized.is_finished);
    }

    #[test]
    fn test_tool_call_defaults() {
        let tool_call =
            ToolCall { name: "test".to_string(), arguments: serde_json::json!({}), id: None };

        assert_eq!(tool_call.name, "test");
        assert!(tool_call.id.is_none());
    }

    #[test]
    fn test_tool_result_error() {
        let tool_result = ToolResult {
            name: "test".to_string(),
            content: serde_json::json!({ "error": "something went wrong" }),
            is_error: true,
            id: None,
        };

        assert!(tool_result.is_error);
        assert!(tool_result.content["error"].is_string());
    }

    // ========================================================================
    // Tool Conversion Tests
    // ========================================================================

    #[test]
    fn test_create_tool_list_from_registry_empty() {
        use drift_tools::ToolRegistry;
        use std::sync::Arc;

        let registry = Arc::new(ToolRegistry::new());
        let tool_list = create_tool_list_from_registry(&registry, SessionContext::test(), false);

        let tools = tool_list.tools.lock().unwrap();
        assert!(tools.is_empty());
    }

    /// Proves the `bypass` flag actually overrides the registry's own static
    /// permission set at aisdk's inline pre-execution call site -- the exact
    /// gap that let a session whose *effective* mode was `bypass` (via
    /// `session/set_mode`) still get denied here, because this function
    /// used to always fall through to `execute_checked`'s registry-static
    /// policy regardless of the session's actual mode.
    #[test]
    fn test_create_tool_list_from_registry_bypass_flag_overrides_denial() {
        use drift_core::permissions::{Permission, PermissionSet};
        use drift_tools::ToolRegistry;
        use std::sync::Arc;

        struct DeniedTool;
        impl drift_tools::Tool for DeniedTool {
            fn name(&self) -> &str {
                "denied_tool"
            }
            fn description(&self) -> &str {
                "A tool the registry's static policy always denies"
            }
            fn required_permissions(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Vec<Permission> {
                vec![Permission::ShellExec("echo hi".to_string())]
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "ran": true }))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("denied_tool", DeniedTool);
        // A static policy with no allow patterns at all: `denied_tool`'s
        // required permission matches nothing, so it always denies when
        // `execute_checked`'s registry-static path is consulted.
        registry.set_permissions(PermissionSet::new());
        let registry = Arc::new(registry);

        let call = |bypass: bool| -> Result<String, String> {
            let tool_list =
                create_tool_list_from_registry(&registry, SessionContext::test(), bypass);
            let tools = tool_list.tools.lock().unwrap();
            let tool = tools.iter().find(|t| t.name == "denied_tool").unwrap();
            futures::executor::block_on(
                tool.execute
                    .call(aisdk::core::tools::ToolContext::default(), serde_json::json!({})),
            )
            .map_err(|e| e.to_string())
        };

        assert!(
            call(false).is_err(),
            "without the bypass flag, the registry's static policy must still deny"
        );
        assert!(
            call(true).is_ok(),
            "with the bypass flag, the call must be allowed regardless of the registry's \
             static policy"
        );
    }

    /// Waits until cancelled (or a safety limit), recording which happened.
    struct WaitsForCancel {
        saw_cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
        finished: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }
    impl drift_tools::Tool for WaitsForCancel {
        fn name(&self) -> &str {
            "waits"
        }
        fn description(&self) -> &str {
            "blocks until cancelled"
        }
        fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &SessionContext,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            use std::sync::atomic::Ordering;
            for _ in 0..300 {
                if drift_tools::cancel::is_cancelled() {
                    self.saw_cancel.store(true, Ordering::SeqCst);
                    return Err("cancelled".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            self.finished.store(true, Ordering::SeqCst);
            Ok(serde_json::json!({}))
        }
    }

    #[tokio::test]
    async fn a_tool_aisdk_runs_inline_stops_when_the_turn_awaiting_it_is_dropped() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let saw = std::sync::Arc::new(AtomicBool::new(false));
        let finished = std::sync::Arc::new(AtomicBool::new(false));
        let mut registry = drift_tools::ToolRegistry::new();
        registry.register(
            "waits",
            WaitsForCancel { saw_cancel: saw.clone(), finished: finished.clone() },
        );
        let registry = std::sync::Arc::new(registry);
        let list = create_cancellable_tool_list_from_registry(
            &registry,
            None,
            SessionContext::test(),
            true,
            true,
        );
        let tool = list.tools.lock().unwrap().remove(0);
        let call =
            tool.execute.call(aisdk::core::tools::ToolContext::default(), serde_json::json!({}));
        let _ = tokio::time::timeout(std::time::Duration::from_millis(100), call).await;
        for _ in 0..100 {
            if saw.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(saw.load(Ordering::SeqCst), "the tool was told its call was abandoned");
        assert!(!finished.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_tool_in_a_non_cancellable_list_still_runs_to_completion() {
        let registry = {
            let mut r = drift_tools::ToolRegistry::new();
            r.register("echo_tool", TestPlain);
            std::sync::Arc::new(r)
        };
        for cancellable in [false, true] {
            let list = create_cancellable_tool_list_from_registry(
                &registry,
                None,
                SessionContext::test(),
                true,
                cancellable,
            );
            let tool = list.tools.lock().unwrap().remove(0);
            let out = tool
                .execute
                .call(aisdk::core::tools::ToolContext::default(), serde_json::json!({}))
                .await
                .unwrap();
            assert!(out.contains("plain"), "{cancellable}: {out}");
        }
    }

    struct TestPlain;
    impl drift_tools::Tool for TestPlain {
        fn name(&self) -> &str {
            "echo_tool"
        }
        fn description(&self) -> &str {
            "plain"
        }
        fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &SessionContext,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            Ok(serde_json::json!({ "plain": true }))
        }
    }

    /// Counts how many times it ran.
    struct CountsRuns(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl drift_tools::Tool for CountsRuns {
        fn name(&self) -> &str {
            "shell_exec"
        }
        fn description(&self) -> &str {
            "counts"
        }
        fn execute(
            &self,
            _input: &serde_json::Value,
            _ctx: &SessionContext,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(serde_json::json!({ "exit_code": 0 }))
        }
    }

    #[tokio::test]
    async fn a_call_that_asks_to_run_in_the_background_is_not_also_run_inline_by_the_sdk() {
        // aisdk executes registry tools while it generates. If it ran this one, the command would
        // run once there and again as the background task.
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = drift_tools::ToolRegistry::new();
        registry.register("shell_exec", CountsRuns(runs.clone()));
        let registry = std::sync::Arc::new(registry);
        for cancellable in [false, true] {
            let list = create_cancellable_tool_list_from_registry(
                &registry,
                None,
                SessionContext::test(),
                true,
                cancellable,
            );
            let tool = list.tools.lock().unwrap().remove(0);
            let ctx = aisdk::core::tools::ToolContext::default();
            let out = tool
                .execute
                .call(ctx.clone(), serde_json::json!({"command": "x", "background": true}))
                .await
                .expect("the placeholder answer is not an error");
            assert!(out.contains("background"), "{cancellable}: {out}");
            assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 0, "{cancellable}: it ran");
            // an ordinary call still runs
            tool.execute.call(ctx, serde_json::json!({"command": "x"})).await.unwrap();
            assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1, "{cancellable}");
            runs.store(0, std::sync::atomic::Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn only_a_real_true_defers_a_call_and_only_for_the_exec_tools() {
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut registry = drift_tools::ToolRegistry::new();
        registry.register("shell_exec", CountsRuns(runs.clone()));
        let registry = std::sync::Arc::new(registry);
        let list =
            create_filtered_tool_list_from_registry(&registry, None, SessionContext::test(), true);
        let tool = list.tools.lock().unwrap().remove(0);
        let ctx = aisdk::core::tools::ToolContext::default();
        for flag in [
            serde_json::json!(false),
            serde_json::json!("true"),
            serde_json::json!(1),
            serde_json::Value::Null,
        ] {
            tool.execute
                .call(ctx.clone(), serde_json::json!({"command": "x", "background": flag}))
                .await
                .unwrap();
        }
        assert_eq!(
            runs.load(std::sync::atomic::Ordering::SeqCst),
            4,
            "none of those is a background request"
        );
    }

    #[test]
    fn test_create_tool_list_from_registry_with_tools() {
        use drift_tools::ToolRegistry;
        use std::sync::Arc;

        struct TestTool1;
        impl drift_tools::Tool for TestTool1 {
            fn name(&self) -> &str {
                "test_tool1"
            }
            fn description(&self) -> &str {
                "Test tool 1"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "result": "tool1" }))
            }
        }

        struct TestTool2;
        impl drift_tools::Tool for TestTool2 {
            fn name(&self) -> &str {
                "test_tool2"
            }
            fn description(&self) -> &str {
                "Test tool 2"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "result": "tool2" }))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("tool1", TestTool1);
        registry.register("tool2", TestTool2);
        let registry = Arc::new(registry);

        let tool_list = create_tool_list_from_registry(&registry, SessionContext::test(), false);
        let tools = tool_list.tools.lock().unwrap();

        assert_eq!(tools.len(), 2);
        let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert!(tool_names.contains(&"test_tool1"));
        assert!(tool_names.contains(&"test_tool2"));
    }

    #[test]
    fn test_drift_tool_to_aisdk_tool() {
        struct TestTool;
        impl drift_tools::Tool for TestTool {
            fn name(&self) -> &str {
                "test_tool"
            }
            fn description(&self) -> &str {
                "A test tool"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "result": "success" }))
            }
        }

        let aisdk_tool = drift_tool_to_aisdk_tool(TestTool, SessionContext::test());
        assert_eq!(aisdk_tool.name, "test_tool");
        assert_eq!(aisdk_tool.description, "A test tool");
    }

    #[test]
    fn test_create_filtered_tool_list_from_registry_no_filter() {
        use drift_tools::ToolRegistry;
        use std::sync::Arc;

        struct TestTool1;
        impl drift_tools::Tool for TestTool1 {
            fn name(&self) -> &str {
                "tool1"
            }
            fn description(&self) -> &str {
                "Test tool 1"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "result": "tool1" }))
            }
        }

        struct TestTool2;
        impl drift_tools::Tool for TestTool2 {
            fn name(&self) -> &str {
                "tool2"
            }
            fn description(&self) -> &str {
                "Test tool 2"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "result": "tool2" }))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("tool1", TestTool1);
        registry.register("tool2", TestTool2);
        let registry = Arc::new(registry);

        let tool_list =
            create_filtered_tool_list_from_registry(&registry, None, SessionContext::test(), false);
        let tools = tool_list.tools.lock().unwrap();

        assert_eq!(tools.len(), 2);
    }

    #[test]
    fn test_create_filtered_tool_list_from_registry_with_filter() {
        use drift_tools::ToolRegistry;
        use std::sync::Arc;

        struct TestTool1;
        impl drift_tools::Tool for TestTool1 {
            fn name(&self) -> &str {
                "tool1"
            }
            fn description(&self) -> &str {
                "Test tool 1"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "result": "tool1" }))
            }
        }

        struct TestTool2;
        impl drift_tools::Tool for TestTool2 {
            fn name(&self) -> &str {
                "tool2"
            }
            fn description(&self) -> &str {
                "Test tool 2"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "result": "tool2" }))
            }
        }

        struct TestTool3;
        impl drift_tools::Tool for TestTool3 {
            fn name(&self) -> &str {
                "tool3"
            }
            fn description(&self) -> &str {
                "Test tool 3"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "result": "tool3" }))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("tool1", TestTool1);
        registry.register("tool2", TestTool2);
        registry.register("tool3", TestTool3);
        let registry = Arc::new(registry);

        let filter = vec!["tool1".to_string(), "tool3".to_string()];
        let tool_list = create_filtered_tool_list_from_registry(
            &registry,
            Some(&filter),
            SessionContext::test(),
            false,
        );
        let tools = tool_list.tools.lock().unwrap();

        assert_eq!(tools.len(), 2);
        let tool_names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert!(tool_names.contains(&"tool1"));
        assert!(tool_names.contains(&"tool3"));
        assert!(!tool_names.contains(&"tool2"));
    }

    #[test]
    fn test_create_filtered_tool_list_from_registry_empty_filter() {
        use drift_tools::ToolRegistry;
        use std::sync::Arc;

        struct TestTool;
        impl drift_tools::Tool for TestTool {
            fn name(&self) -> &str {
                "tool1"
            }
            fn description(&self) -> &str {
                "Test tool"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "result": "tool1" }))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("tool1", TestTool);
        let registry = Arc::new(registry);

        let filter = Vec::new();
        let tool_list = create_filtered_tool_list_from_registry(
            &registry,
            Some(&filter),
            SessionContext::test(),
            false,
        );
        let tools = tool_list.tools.lock().unwrap();

        assert!(tools.is_empty());
    }

    #[test]
    fn test_create_filtered_tool_list_from_registry_nonexistent_filter() {
        use drift_tools::ToolRegistry;
        use std::sync::Arc;

        struct TestTool;
        impl drift_tools::Tool for TestTool {
            fn name(&self) -> &str {
                "tool1"
            }
            fn description(&self) -> &str {
                "Test tool"
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({ "result": "tool1" }))
            }
        }

        let mut registry = ToolRegistry::new();
        registry.register("tool1", TestTool);
        let registry = Arc::new(registry);

        let filter = vec!["nonexistent".to_string()];
        let tool_list = create_filtered_tool_list_from_registry(
            &registry,
            Some(&filter),
            SessionContext::test(),
            false,
        );
        let tools = tool_list.tools.lock().unwrap();

        assert!(tools.is_empty());
    }

    #[test]
    fn test_drift_tool_to_aisdk_tool_with_parameters_schema() {
        struct SchemaTool;
        impl drift_tools::Tool for SchemaTool {
            fn name(&self) -> &str {
                "schema-tool"
            }
            fn description(&self) -> &str {
                "Tool with schema"
            }
            fn parameters_schema(&self) -> schemars::Schema {
                serde_json::from_value(serde_json::json!({
                    "type": "object",
                    "properties": {
                        "input": { "type": "string" }
                    }
                }))
                .unwrap()
            }
            fn execute(
                &self,
                _input: &serde_json::Value,
                _ctx: &SessionContext,
            ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
                Ok(serde_json::json!({}))
            }
        }

        let aisdk_tool = drift_tool_to_aisdk_tool(SchemaTool, SessionContext::test());
        assert_eq!(aisdk_tool.name, "schema-tool");
        let schema_json = serde_json::to_value(&aisdk_tool.input_schema).unwrap();
        assert_eq!(schema_json["type"], "object");
        assert!(schema_json["properties"].is_object());
    }

    struct FakeMcpClient {
        captured: std::sync::Mutex<Option<(String, serde_json::Value)>>,
        reply: serde_json::Value,
    }

    impl drift_tools::McpClientProvider for FakeMcpClient {
        fn execute_tool<'a>(
            &'a self,
            tool_name: &'a str,
            arguments: serde_json::Value,
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = Result<serde_json::Value, drift_tools::McpError>>
                    + Send
                    + 'a,
            >,
        > {
            *self.captured.lock().unwrap() = Some((tool_name.to_string(), arguments));
            let reply = self.reply.clone();
            Box::pin(async move { Ok(reply) })
        }

        fn list_tools_with_schema<'a>(
            &'a self,
        ) -> Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Vec<drift_tools::McpToolInfo>, drift_tools::McpError>,
                    > + Send
                    + 'a,
            >,
        > {
            Box::pin(async move { Ok(Vec::new()) })
        }

        fn connect_stdio<'a>(
            &'a self,
            _name: String,
            _command: String,
            _args: Vec<String>,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>>
        {
            Box::pin(async move { Ok(()) })
        }

        fn connect_http<'a>(
            &'a self,
            _name: String,
            _url: String,
            _auth_header: Option<String>,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>>
        {
            Box::pin(async move { Ok(()) })
        }

        fn disconnect<'a>(
            &'a self,
            _name: String,
        ) -> Pin<Box<dyn std::future::Future<Output = Result<(), drift_tools::McpError>> + Send + 'a>>
        {
            Box::pin(async move { Ok(()) })
        }
    }

    #[tokio::test]
    async fn create_mcp_aisdk_tool_preserves_metadata_and_invokes_client() {
        use aisdk::core::tools::ToolContext;

        let info = drift_tools::McpToolInfo {
            name: "files__read".to_string(),
            description: Some("Read a file".to_string()),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": { "path": { "type": "string" } }
            }),
        };
        let client = Arc::new(FakeMcpClient {
            captured: std::sync::Mutex::new(None),
            reply: serde_json::json!({ "content": "hello" }),
        });

        let tool = create_mcp_aisdk_tool(
            info,
            Arc::clone(&client) as Arc<dyn drift_tools::McpClientProvider + Send + Sync>,
        );

        assert_eq!(tool.name, "files__read");
        assert_eq!(tool.description, "Read a file");
        let schema_json = serde_json::to_value(&tool.input_schema).unwrap();
        assert_eq!(schema_json["type"], "object");
        assert_eq!(schema_json["properties"]["path"]["type"], "string");
        assert_eq!(
            schema_json["properties"]["timeout_secs"]["type"], "integer",
            "MCP tool schemas must also advertise the generic timeout_secs override: {schema_json}"
        );

        let out = tool
            .execute
            .call(ToolContext::default(), serde_json::json!({ "path": "/tmp/x" }))
            .await
            .expect("tool call succeeds");
        assert!(out.contains("hello"));

        let captured = client.captured.lock().unwrap();
        let (name, args) = captured.as_ref().expect("execute_tool was called");
        assert_eq!(name, "files__read");
        assert_eq!(args["path"], "/tmp/x");
    }

    #[tokio::test]
    async fn create_mcp_aisdk_tool_falls_back_on_invalid_schema() {
        let info = drift_tools::McpToolInfo {
            name: "srv__tool".to_string(),
            description: None,
            input_schema: serde_json::json!("not-a-schema-object"),
        };
        let client = Arc::new(FakeMcpClient {
            captured: std::sync::Mutex::new(None),
            reply: serde_json::Value::Null,
        });

        let tool = create_mcp_aisdk_tool(
            info,
            client as Arc<dyn drift_tools::McpClientProvider + Send + Sync>,
        );
        assert_eq!(tool.description, "");
        let schema_json = serde_json::to_value(&tool.input_schema).unwrap();
        assert_eq!(schema_json["type"], "object");
    }

    #[tokio::test(start_paused = true)]
    async fn gemini_silence_times_out_before_or_after_output_even_with_empty_events() {
        use aisdk::core::language_model::{LanguageModelStream, LanguageModelStreamChunkType as C};
        use tokio::time::{Duration, Instant, sleep};

        for partial in [false, true] {
            let (tx, mut stream) = LanguageModelStream::new();
            let (sink, _rx) = tokio::sync::mpsc::unbounded_channel();
            let start = Instant::now();
            let producer = tokio::spawn(async move {
                if partial {
                    tx.send(C::TextDelta("partial".into())).unwrap();
                }
                sleep(Duration::from_secs(60)).await;
                tx.send(C::TextDelta(String::new())).unwrap();
                tx.closed().await;
            });
            let err =
                DriftProvider::drain_stream(&mut stream, &sink, "openai-compatible", "gemini-test")
                    .await
                    .unwrap_err();
            assert!(matches!(err, DriftProviderError::StreamIdle { seconds: 90, .. }));
            assert!(!is_transient(&err));
            assert_eq!(start.elapsed(), Duration::from_secs(90));
            drop(stream);
            producer.await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn gemini_progress_resets_idle_window_and_tools_have_their_own_deadline() {
        use aisdk::core::language_model::{LanguageModelStream, LanguageModelStreamChunkType as C};
        use aisdk::core::{ToolCallInfo, ToolResultInfo};
        use tokio::time::{Duration, sleep};
        let (tx, mut stream) = LanguageModelStream::new();
        let (sink, _rx) = tokio::sync::mpsc::unbounded_channel();
        let producer = tokio::spawn(async move {
            for delta in [
                C::ReasoningDelta("plan".into()),
                C::TextDelta("OK".into()),
                C::ToolCallDelta { id: "a".into(), delta: "{}".into() },
                C::ToolCallAvailable(ToolCallInfo::new("demo")),
            ] {
                sleep(Duration::from_secs(65)).await;
                tx.send(delta).unwrap();
            }
            sleep(Duration::from_secs(240)).await;
            tx.send(C::ToolCallEnd(ToolResultInfo::new("demo"))).unwrap();
            sleep(Duration::from_secs(5)).await;
        });
        let out =
            DriftProvider::drain_stream(&mut stream, &sink, "openai-compatible", "gemini-test")
                .await
                .unwrap();
        producer.await.unwrap();
        assert_eq!(out.text, "OK");
        assert_eq!(out.tool_results.len(), 1);
    }

    #[tokio::test]
    async fn drain_stream_aggregates_text_reasoning_and_tool_calls() {
        use aisdk::core::language_model::LanguageModelStreamChunkType as C;
        use aisdk::core::tools::{ToolCallInfo, ToolDetails, ToolResultInfo};

        // Build a synthetic chunk sequence: reasoning, text, then a tool call+result.
        let call = ToolCallInfo {
            tool: ToolDetails { name: "search".into(), id: "call-1".into() },
            input: serde_json::json!({ "q": "rust" }),
            ..Default::default()
        };

        let result = ToolResultInfo {
            tool: ToolDetails { name: "search".into(), id: "call-1".into() },
            output: Ok(serde_json::json!({ "hits": 3 })),
            ..Default::default()
        };

        let chunks = vec![
            C::ReasoningDelta("think".into()),
            C::TextDelta("answer".into()),
            C::ToolCallAvailable(call),
            C::ToolCallEnd(result),
        ];

        // LanguageModelStream is constructed via its `new()` -> (sender, stream);
        // push the chunks through the sender then drop it to close the stream.
        let (tx_chunks, mut stream) = aisdk::core::language_model::LanguageModelStream::new();
        for c in chunks {
            let _ = tx_chunks.send(c);
        }
        drop(tx_chunks);

        let (sink, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamDelta>();
        let out =
            DriftProvider::drain_stream(&mut stream, &sink, "openai-compatible", "test-model")
                .await
                .expect("drain ok");

        assert_eq!(out.text, "answer");
        assert_eq!(out.reasoning_content.as_deref(), Some("think"));
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(out.tool_calls[0].name, "search");
        assert_eq!(out.tool_calls[0].id.as_deref(), Some("call-1"));
        assert_eq!(out.tool_results.len(), 1);
        assert!(!out.tool_results[0].is_error);

        // Sink received the text + reasoning deltas (order: reasoning, text).
        let mut deltas = Vec::new();
        while let Ok(d) = rx.try_recv() {
            deltas.push(d);
        }
        assert_eq!(
            deltas,
            vec![StreamDelta::Reasoning("think".into()), StreamDelta::Text("answer".into()),]
        );
    }

    #[tokio::test]
    async fn mock_provider_streaming_default_emits_whole_text_once() {
        let resp = GenerateResponse { text: "hello world".to_string(), ..Default::default() };
        let mut provider = MockProvider::new(vec![resp]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StreamDelta>();

        let out = provider
            .generate_text_with_tools_streaming(Messages::new(), None, tx)
            .await
            .expect("streaming default should succeed");

        assert_eq!(out.text, "hello world");
        let mut collected = String::new();
        while let Ok(d) = rx.try_recv() {
            if let StreamDelta::Text(t) = d {
                collected.push_str(&t);
            }
        }
        assert_eq!(
            collected, "hello world",
            "default impl streams the whole text as one Text delta"
        );
    }

    // ========================================================================
    // TokenUsage Tests
    // ========================================================================

    #[test]
    fn token_usage_total_is_cache_read_plus_new_plus_output() {
        let u = TokenUsage {
            input_tokens: 100,
            output_tokens: 20,
            cache_read_tokens: 5,
            cache_creation_tokens: 3,
        };
        // total = cache_read + cache_new + output (NOT input).
        assert_eq!(u.total(), 28);
    }

    // ========================================================================
    // token_usage_from_aisdk tests — the DeepSeek/OpenAI-chat-completions
    // double-counting fix.
    // ========================================================================

    #[test]
    fn token_usage_from_aisdk_subtracts_cached_when_input_includes_it() {
        // DeepSeek/Llama/OpenAICompatible (and OpenAI itself) report
        // input_tokens as the TOTAL prompt size, with cached_tokens a subset
        // of it — not additional tokens. A fully cached 20K-token prompt
        // must report input=0, cache_read=20K, not input=20K, cache_read=20K
        // (which double-counts the same tokens under two labels).
        let usage = aisdk::core::language_model::Usage {
            input_tokens: Some(20_400),
            output_tokens: Some(69),
            cached_tokens: Some(20_400),
            reasoning_tokens: None,
            cache_miss_tokens: Some(0),
        };
        let t = token_usage_from_aisdk(&usage, true);
        assert_eq!(t.input_tokens, 0, "fully-cached prompt must report zero NEW input");
        assert_eq!(t.cache_read_tokens, 20_400);
        assert_eq!(t.output_tokens, 69);
        assert_eq!(t.cache_creation_tokens, 0);
    }

    #[test]
    fn token_usage_from_aisdk_partial_cache_hit_when_input_includes_cached() {
        let usage = aisdk::core::language_model::Usage {
            input_tokens: Some(1000),
            output_tokens: Some(50),
            cached_tokens: Some(300),
            reasoning_tokens: None,
            cache_miss_tokens: Some(700),
        };
        let t = token_usage_from_aisdk(&usage, true);
        assert_eq!(t.input_tokens, 700, "new input = total - cached, not the raw total");
        assert_eq!(t.cache_read_tokens, 300);
    }

    #[test]
    fn token_usage_from_aisdk_no_cache_hit_is_unaffected() {
        let usage = aisdk::core::language_model::Usage {
            input_tokens: Some(500),
            output_tokens: Some(10),
            cached_tokens: Some(0),
            reasoning_tokens: None,
            cache_miss_tokens: Some(500),
        };
        let t = token_usage_from_aisdk(&usage, true);
        assert_eq!(t.input_tokens, 500);
        assert_eq!(t.cache_read_tokens, 0);
    }

    #[test]
    fn token_usage_from_aisdk_anthropic_input_is_additive_not_subtracted() {
        // Anthropic's native usage already reports input_tokens as the
        // non-cached portion; cache_read/cache_creation are separate,
        // additive counters. input_includes_cached=false must leave
        // input_tokens untouched.
        let usage = aisdk::core::language_model::Usage {
            input_tokens: Some(50),
            output_tokens: Some(12),
            cached_tokens: Some(10_000),
            reasoning_tokens: None,
            cache_miss_tokens: None,
        };
        let t = token_usage_from_aisdk(&usage, false);
        assert_eq!(t.input_tokens, 50, "Anthropic's input_tokens must not be reduced");
        assert_eq!(t.cache_read_tokens, 10_000);
    }

    #[test]
    fn token_usage_from_aisdk_missing_fields_default_to_zero() {
        let usage = aisdk::core::language_model::Usage {
            input_tokens: None,
            output_tokens: None,
            cached_tokens: None,
            reasoning_tokens: None,
            cache_miss_tokens: None,
        };
        let t = token_usage_from_aisdk(&usage, true);
        assert_eq!(t.input_tokens, 0);
        assert_eq!(t.output_tokens, 0);
        assert_eq!(t.cache_read_tokens, 0);
        assert_eq!(t.cache_creation_tokens, 0);
    }

    #[test]
    fn generate_response_usage_defaults_to_none() {
        let r = GenerateResponse::default();
        assert!(r.usage.is_none(), "usage must default to None for backward compatibility");
    }
    #[test]
    fn tool_call_extra_content_replay_injects_only_for_matching_provider_and_model() {
        let sig = serde_json::json!({"google": {"thought_signature": "sig_abc"}});
        let replay = build_tool_call_extra_content_replay(
            "openai-compatible",
            "gemini-3-flash-preview",
            vec![serde_json::json!({
                "tool_call_id": "call_1",
                "extra_content": sig,
            })],
        )
        .expect("replay should be constructed");

        let mut tc1 = aisdk::core::tools::ToolCallInfo::new("bash");
        tc1.id("call_1");
        let mut tc2 = aisdk::core::tools::ToolCallInfo::new("read");
        tc2.id("call_2");
        let extensions = aisdk::extensions::Extensions::default();
        extensions.insert(replay);

        let mut messages = vec![aisdk::core::Message::Assistant(aisdk::core::AssistantMessage {
            content:
                aisdk::core::language_model::LanguageModelResponseContentType::ReasonedResponse {
                    reasoning: String::new(),
                    text: String::new(),
                    tool_calls: vec![tc1, tc2],
                    extensions,
                },
            usage: None,
        })];

        // Mismatched provider/model must not inject.
        inject_tool_call_extra_content(&mut messages, "openai-compatible", "other-model");
        if let aisdk::core::Message::Assistant(a) = &messages[0]
            && let aisdk::core::language_model::LanguageModelResponseContentType::ReasonedResponse {
                tool_calls,
                ..
            } = &a.content
        {
            assert!(tool_calls[0].extensions.get::<ToolCallExtraContent>().value.is_none());
        } else {
            panic!("unexpected message shape");
        }

        // A fallback request is built from a clone of the original history.
        let fallback_history = messages.clone();
        // Matching provider/model injects onto the matching tool_call_id only.
        inject_tool_call_extra_content(
            &mut messages,
            "openai-compatible",
            "gemini-3-flash-preview",
        );
        if let aisdk::core::Message::Assistant(a) = &messages[0]
            && let aisdk::core::language_model::LanguageModelResponseContentType::ReasonedResponse {
                tool_calls,
                ..
            } = &a.content
        {
            assert_eq!(
                tool_calls[0].extensions.get::<ToolCallExtraContent>().value.as_ref(),
                Some(&sig)
            );
            assert!(tool_calls[1].extensions.get::<ToolCallExtraContent>().value.is_none());
        } else {
            panic!("unexpected message shape");
        }
        if let aisdk::core::Message::Assistant(a) = &fallback_history[0]
            && let aisdk::core::language_model::LanguageModelResponseContentType::ReasonedResponse {
                tool_calls,
                ..
            } = &a.content
        {
            assert!(tool_calls[0].extensions.get::<ToolCallExtraContent>().value.is_none());
        } else {
            panic!("unexpected message shape");
        }
    }
}
