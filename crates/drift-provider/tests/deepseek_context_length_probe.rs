//! Live reproduction test for a reported "DeepSeek keeps returning 400"
//! incident: replays a **real, previously-failing session's** full message
//! history against the actual DeepSeek API to determine whether the size of
//! the conversation (context-length overflow) is the cause.
//!
//! This is a diagnostic tool, not a correctness test of drift's own code --
//! it exists to give an empirical, reproducible answer (checked into the
//! repo, rerunnable by anyone with the session file and an API key) instead
//! of a one-off guess. It complements `drift-provider::is_transient`'s unit
//! tests, which cover drift's *handling* of a transient failure once one
//! occurs; this test is about whether the failure recurs at all when the
//! exact same request is replayed.
//!
//! Requires network access, a real `DEEPSEEK_API_KEY`, and the specific
//! session file to replay -- so it is `#[ignore]`d by default. Run
//! explicitly:
//!
//! ```bash
//! DEEPSEEK_API_KEY=sk-... \
//! DRIFT_REPLAY_SESSION=/path/to/messages.json \
//! cargo test -p drift-provider --test deepseek_context_length_probe \
//!     -- --ignored --nocapture
//! ```
//!
//! `DRIFT_REPLAY_SESSION` must point at a drift session's `messages.json`
//! (the on-disk persisted format, e.g. under
//! `~/.drift/sessions/<project>/<session-id>/messages.json`).

use aisdk::core::messages::{Message, SystemMessage};
#[allow(unused_imports)]
// TextGenerator::generate_text is called via trait method syntax below
use drift_provider::{DriftProvider, DriftProviderConfig, TextGenerator};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Mirrors `drift_core::persistence::StoredMessage`'s on-disk shape closely
/// enough to deserialize a real session file and convert to `aisdk`
/// messages, without pulling in `drift-core` (which this crate doesn't
/// otherwise depend on) just for a single `#[ignore]`d diagnostic test.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "role")]
enum StoredMessage {
    #[serde(rename = "system")]
    System { content: String },
    #[serde(rename = "user")]
    User { content: String },
    #[serde(rename = "assistant")]
    Assistant {
        content: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
    },
    #[serde(rename = "tool_call")]
    ToolCall { tool_name: String, tool_call_id: String, input: serde_json::Value },
    #[serde(rename = "reasoned_tool_call")]
    ReasonedToolCall { text: String, reasoning: String, tool_calls: Vec<StoredToolCall> },
    #[serde(rename = "tool")]
    Tool {
        tool_name: String,
        tool_call_id: String,
        output: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredToolCall {
    tool_name: String,
    tool_call_id: String,
    input: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize)]
struct StoredMessageEnvelope {
    #[serde(flatten)]
    message: StoredMessage,
}

fn to_aisdk_message(m: &StoredMessage) -> Message {
    use aisdk::core::language_model::LanguageModelResponseContentType;
    use aisdk::core::messages::{AssistantMessage, UserMessage};
    use aisdk::core::tools::{ToolCallInfo, ToolDetails, ToolResultInfo};

    match m {
        StoredMessage::System { content } => Message::System(SystemMessage::new(content.clone())),
        StoredMessage::User { content, .. } => Message::User(UserMessage::new(content.clone())),
        StoredMessage::Assistant { content, reasoning } => {
            if let Some(reasoning) = reasoning {
                Message::Assistant(AssistantMessage::new(
                    LanguageModelResponseContentType::ReasonedResponse {
                        reasoning: reasoning.clone(),
                        text: content.clone(),
                        tool_calls: Vec::new(),
                        extensions: Default::default(),
                    },
                    None,
                ))
            } else {
                Message::Assistant(AssistantMessage::new(
                    LanguageModelResponseContentType::Text(content.clone()),
                    None,
                ))
            }
        }
        StoredMessage::ToolCall { tool_name, tool_call_id, input } => {
            let mut info = ToolCallInfo::new(tool_name.clone());
            info.tool = ToolDetails { name: tool_name.clone(), id: tool_call_id.clone() };
            info.input = input.clone();
            Message::Assistant(AssistantMessage::new(
                LanguageModelResponseContentType::ToolCall(info),
                None,
            ))
        }
        StoredMessage::ReasonedToolCall { text, reasoning, tool_calls } => {
            let calls = tool_calls
                .iter()
                .map(|c| {
                    let mut info = ToolCallInfo::new(c.tool_name.clone());
                    info.tool =
                        ToolDetails { name: c.tool_name.clone(), id: c.tool_call_id.clone() };
                    info.input = c.input.clone();
                    info
                })
                .collect();
            Message::Assistant(AssistantMessage::new(
                LanguageModelResponseContentType::ReasonedResponse {
                    reasoning: reasoning.clone(),
                    text: text.clone(),
                    tool_calls: calls,
                    extensions: Default::default(),
                },
                None,
            ))
        }
        StoredMessage::Tool { tool_name, tool_call_id, output, error } => {
            let mut info = ToolResultInfo::new(tool_name.clone());
            info.tool = ToolDetails { name: tool_name.clone(), id: tool_call_id.clone() };
            match error {
                Some(e) => info.output = Err(aisdk::error::Error::ToolCallError(e.clone())),
                None => info.output = Ok(output.clone()),
            }
            Message::Tool(info)
        }
    }
}

fn load_session_messages(path: &PathBuf) -> Vec<Message> {
    let raw =
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("failed to read {path:?}: {e}"));
    let envelopes: Vec<StoredMessageEnvelope> = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse {path:?} as stored messages: {e}"));
    envelopes.iter().map(|e| to_aisdk_message(&e.message)).collect()
}

fn require_env(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| {
        panic!(
            "{name} must be set to run this diagnostic test -- see the module doc for the \
             full invocation"
        )
    })
}

/// Replays a real (previously-failing, per the bug report) session's full
/// message history against the live DeepSeek API and reports whether it
/// still fails. A clean success here is evidence *against* context-length
/// overflow as the cause (the exact request that supposedly overflowed the
/// model's context succeeds when sent as-is); a reproduced 400 would be
/// evidence *for* it.
///
/// This assertion intentionally does NOT fail the test either way -- its
/// purpose is diagnosis, not a pass/fail gate on drift's own code -- but it
/// prints a clear verdict so `--nocapture` output is directly actionable.
#[tokio::test]
#[ignore = "requires network access, a real DEEPSEEK_API_KEY, and a session file to replay"]
async fn replay_full_session_history_against_deepseek() {
    let api_key = require_env("DEEPSEEK_API_KEY");
    let session_path = PathBuf::from(require_env("DRIFT_REPLAY_SESSION"));

    let messages = load_session_messages(&session_path);
    assert!(!messages.is_empty(), "loaded session must not be empty: {session_path:?}");

    let body_estimate: usize = messages.iter().map(|m| format!("{m:?}").len()).sum();
    eprintln!(
        "Replaying {} messages (~{} bytes, ~{} approx tokens) from {:?}",
        messages.len(),
        body_estimate,
        body_estimate / 3,
        session_path
    );

    let model = std::env::var("DRIFT_REPLAY_MODEL").unwrap_or_else(|_| "deepseek-v4-flash".into());
    let base_url = std::env::var("DRIFT_REPLAY_BASE_URL")
        .unwrap_or_else(|_| "https://api.deepseek.com/v1".into());

    let config = DriftProviderConfig::new("deepseek", &model)
        .with_api_key(&api_key)
        .with_base_url(&base_url);
    let mut provider =
        DriftProvider::new(config).unwrap_or_else(|e| panic!("failed to build provider: {e}"));

    match provider.generate_text(messages).await {
        Ok(resp) => {
            eprintln!(
                "VERDICT: full history REPLAYED SUCCESSFULLY (text_len={}). This is evidence \
                 AGAINST context-length overflow as the cause of the original 400 -- the exact \
                 same request that supposedly overflowed the model's context was accepted and \
                 answered.",
                resp.text.len()
            );
        }
        Err(e) => {
            let status = drift_provider::http_status(&e);
            let is_overflow = drift_provider::is_context_overflow(&e);
            eprintln!(
                "VERDICT: full history FAILED to replay (status={status:?}, \
                 is_context_overflow={is_overflow}): {e}\n\
                 This reproduces the original failure and is evidence FOR context-length \
                 overflow (or another persistent, content-dependent rejection) as the cause."
            );
        }
    }
}
