//! Building the conversation messages for tool calls and their results.

use super::*;

impl AcpServer {
    /// Builds the assistant-turn messages for a response that requested tools.
    ///
    /// Strict providers (Anthropic, OpenAI) require every `tool_result` to be
    /// preceded by an assistant `tool_use`/`tool_call` block carrying the same
    /// id. Persisting only the assistant *text* (and then the tool results)
    /// leaves the results orphaned, so the next replay is rejected with HTTP
    /// 400.
    ///
    /// Shapes emitted (see the inline comments for the API-compat rationale):
    /// - no reasoning, ≤1 call, and the provider doesn't require the
    ///   `reasoning_content` field: optional text message + one `ToolCall`
    ///   message (unchanged simple path),
    /// - reasoning present, ≥2 parallel calls, or `requires_reasoning_content`
    ///   is set: exactly ONE `ReasonedResponse` message carrying reasoning +
    ///   text + all calls.
    ///
    /// `requires_reasoning_content` is true for providers whose thinking
    /// mode (e.g. DeepSeek) rejects a replayed assistant message that omits
    /// `reasoning_content` entirely -- even on a turn that produced none --
    /// with a deterministic 400 on every later request built from that
    /// history. Forcing the `ReasonedResponse` shape (with `reasoning: ""`)
    /// for such providers keeps the field present regardless of whether this
    /// particular turn reasoned. See
    /// [`ServerState::requires_reasoning_content_field`].
    pub(super) fn create_assistant_tool_call_messages(
        text: &str,
        tool_calls: &[ToolCall],
        reasoning_content: Option<&str>,
        requires_reasoning_content: bool,
        replay: Option<&drift_core::ProviderReplay>,
    ) -> Vec<Message> {
        // Builds a ToolCallInfo, defaulting non-object arguments to `{}`:
        // MCP tools can produce null inputs (e.g. contexts__status with no
        // arguments) and Anthropic requires tool_use.input to be an object.
        let to_info = |tc: &ToolCall| {
            let mut info = ToolCallInfo::new(tc.name.clone());
            if let Some(id) = &tc.id {
                info.id(id.clone());
            }
            let input =
                if tc.arguments.is_object() { tc.arguments.clone() } else { serde_json::json!({}) };
            info.input(input);
            info
        };

        let has_reasoning = reasoning_content.is_some_and(|r| !r.is_empty());
        // The simple, reasoning-less shapes below serialize with no
        // `reasoning_content` field at all. A thinking-mode provider treats
        // that as malformed regardless of whether this turn reasoned, so
        // such providers always take the `ReasonedResponse` branch instead.
        let replay = replay.filter(|r| !r.is_empty());
        let use_simple_shape = !has_reasoning && !requires_reasoning_content && replay.is_none();

        // A single plain tool call stays the simple `ToolCall` variant; text
        // (when present) precedes it as its own message. Anthropic-side
        // conversion merges consecutive same-role messages into blocks, and
        // OpenAI-side accepts assistant text directly before a tool-call
        // assistant message.
        if use_simple_shape && tool_calls.len() == 1 && text.is_empty() {
            return vec![Message::Assistant(aisdk::core::AssistantMessage {
                content: LanguageModelResponseContentType::ToolCall(to_info(&tool_calls[0])),
                usage: None,
            })];
        }

        if use_simple_shape && tool_calls.len() <= 1 {
            // Text plus at most one call: text message, then the call.
            let mut messages = Vec::with_capacity(2);
            if !text.is_empty() {
                messages.push(Message::Assistant(aisdk::core::AssistantMessage {
                    content: LanguageModelResponseContentType::Text(text.to_string()),
                    usage: None,
                }));
            }
            if let Some(tc) = tool_calls.first() {
                messages.push(Message::Assistant(aisdk::core::AssistantMessage {
                    content: LanguageModelResponseContentType::ToolCall(to_info(tc)),
                    usage: None,
                }));
            }
            return messages;
        }

        // Reasoning present, or multiple (parallel) tool calls: emit ONE
        // message carrying reasoning + text + all calls.
        //
        // Parallel calls must never be persisted as consecutive single-call
        // assistant messages: Anthropic-shaped APIs tolerate that shape, but
        // OpenAI-shaped ones (OpenAI, DeepSeek) reject its replay with HTTP
        // 400 ("An assistant message with 'tool_calls' must be followed by
        // tool messages responding to each 'tool_call_id'"), which broke
        // switching a session from an Anthropic-shaped provider to an
        // OpenAI-shaped one. One `ReasonedResponse` message serializes to the
        // canonical form both API families accept: a single assistant turn
        // with every call attached (empty reasoning/text are skipped by the
        // provider conversions).
        //
        // Thinking models (e.g. DeepSeek) additionally require the
        // assistant's `reasoning_content` to be replayed alongside its tool
        // calls — without it the continuation fails with HTTP 400
        // ("reasoning_content in the thinking mode must be passed back").
        //
        // A provider's own reasoning state for this turn (`replay`) rides along in the message's
        // extensions, so the next call of the same turn can send it back instead of paying for
        // the model to reason again.
        let extensions = aisdk::extensions::Extensions::default();
        if let Some(replay) = replay {
            extensions.insert(replay.clone());
        }
        vec![Message::Assistant(aisdk::core::AssistantMessage {
            content: LanguageModelResponseContentType::ReasonedResponse {
                reasoning: reasoning_content.unwrap_or_default().to_string(),
                text: text.to_string(),
                tool_calls: tool_calls.iter().map(to_info).collect(),
                extensions,
            },
            usage: None,
        })]
    }

    /// Creates an aisdk Tool message from our ToolResult.
    ///
    /// A successful result whose JSON output carries a top-level `media`
    /// array (the convention `media_read` and any future vision-capable
    /// tool use — see `drift_tools::tools::media::MediaReadTool`) is split:
    /// `media` is lifted into `ToolResultInfo::media` so provider
    /// conversions embed it as a native image content block, and the field
    /// is removed from the JSON `output` sent alongside it -- otherwise the
    /// same base64 payload would be duplicated in both the text and image
    /// parts of the `tool_result`, wasting tokens on a copy the model never
    /// reads as text.
    pub(super) fn create_tool_message(result: &ToolResult) -> Message {
        let mut tool_info = AisdkToolResultInfo::new(&result.name);
        if let Some(id) = &result.id {
            tool_info.id(id.clone());
        }
        if result.is_error {
            tool_info.output(serde_json::json!({ "error": result.content }));
            return Message::Tool(tool_info);
        }

        let mut content = result.content.clone();
        if let Some(media) = Self::extract_tool_media(&mut content) {
            tool_info.media(media);
        }
        tool_info.output(content);
        Message::Tool(tool_info)
    }

    /// Removes and converts a top-level `media: [{data, mime_type}, ...]`
    /// array from `content` in place, returning the converted attachments
    /// (or `None` when absent/malformed — a tool result without this exact
    /// shape is left completely untouched, `content` included).
    ///
    /// This is the last line of defense before an entry becomes a native
    /// image content block sent to the provider: any tool -- not just
    /// `media_read` -- could in principle report `media` for bytes that
    /// aren't actually a decodable image (a bug, a misbehaving MCP tool, a
    /// script). `drift_tools::validate_and_cap_tool_media` decodes and caps
    /// each entry the same way `media_read` itself does; an entry that
    /// fails to decode as an image is dropped rather than forwarded, since
    /// sending it anyway would fail opaquely at request time ("Could not
    /// process image") instead of being caught here, and would keep
    /// failing on every subsequent turn for as long as it stays in the
    /// session's in-memory history.
    pub(super) fn extract_tool_media(
        content: &mut serde_json::Value,
    ) -> Option<Vec<aisdk::core::messages::MediaContent>> {
        let obj = content.as_object_mut()?;
        let raw = obj.remove("media")?;
        let media: Vec<aisdk::core::messages::MediaContent> = raw
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                let data = entry.get("data")?.as_str()?;
                let mime_type = entry.get("mime_type")?.as_str()?;
                let (data, mime_type) = drift_tools::validate_and_cap_tool_media(
                    data,
                    mime_type,
                    drift_tools::DEFAULT_MAX_BYTES,
                    drift_tools::DEFAULT_MAX_DIMENSION_PX,
                )?;
                Some(aisdk::core::messages::MediaContent::new(data, mime_type))
            })
            .collect();
        if media.is_empty() {
            // Nothing usable was extracted (not an array, or every entry was
            // malformed/undecodable): put `media` back rather than silently
            // dropping the field the caller might still want to see as
            // plain JSON text.
            obj.insert("media".to_string(), raw);
            return None;
        }
        Some(media)
    }
}
