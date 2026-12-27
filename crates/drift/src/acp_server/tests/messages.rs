use super::*;

#[test]
fn test_assistant_tool_call_messages_preserve_id_and_name() {
    // Strict providers reject a tool_result whose id has no matching
    // assistant tool_use. The persisted assistant turn must therefore carry
    // a ToolCall block with the originating id/name, not just the text.
    let calls = vec![ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "NYC" }),
        id: Some("call-abc".to_string()),
    }];
    let messages =
        AcpServer::create_assistant_tool_call_messages("Let me check.", &calls, None, false, None);

    // One text message + one tool-call message.
    assert_eq!(messages.len(), 2);
    let tool_call = messages
        .iter()
        .find_map(|m| match m {
            Message::Assistant(a) => match &a.content {
                LanguageModelResponseContentType::ToolCall(info) => Some(info),
                _ => None,
            },
            _ => None,
        })
        .expect("expected an assistant ToolCall message");
    assert_eq!(tool_call.tool.id, "call-abc");
    assert_eq!(tool_call.tool.name, "get_weather");
}

#[test]
fn test_assistant_tool_call_messages_skip_empty_text() {
    let calls = vec![ToolCall {
        name: "do_thing".to_string(),
        arguments: serde_json::json!({}),
        id: Some("call-1".to_string()),
    }];
    let messages = AcpServer::create_assistant_tool_call_messages("", &calls, None, false, None);
    // Empty text must not produce a stray empty assistant text message.
    assert_eq!(messages.len(), 1);
}

#[test]
fn test_parallel_tool_calls_collapse_into_one_message() {
    // Parallel calls persisted as consecutive single-call assistant
    // messages replay fine against Anthropic-shaped APIs but are rejected
    // by OpenAI-shaped ones (DeepSeek: "An assistant message with
    // 'tool_calls' must be followed by tool messages responding to each
    // 'tool_call_id'"), breaking provider switching. They must collapse
    // into ONE multi-call message.
    let calls = vec![
        ToolCall {
            name: "file_read".to_string(),
            arguments: serde_json::json!({ "path": "a.rs" }),
            id: Some("call-a".to_string()),
        },
        ToolCall {
            name: "directory_list".to_string(),
            arguments: serde_json::json!({ "path": "." }),
            id: Some("call-b".to_string()),
        },
    ];
    let messages = AcpServer::create_assistant_tool_call_messages("", &calls, None, false, None);
    assert_eq!(messages.len(), 1, "parallel calls must be one message");
    match &messages[0] {
        Message::Assistant(a) => match &a.content {
            LanguageModelResponseContentType::ReasonedResponse {
                reasoning,
                text,
                tool_calls,
                ..
            } => {
                assert!(reasoning.is_empty());
                assert!(text.is_empty());
                assert_eq!(tool_calls.len(), 2);
                assert_eq!(tool_calls[0].tool.id, "call-a");
                assert_eq!(tool_calls[1].tool.id, "call-b");
            }
            other => panic!("expected ReasonedResponse, got {other:?}"),
        },
        _ => panic!("expected an assistant message"),
    }
}

#[test]
fn test_parallel_tool_calls_with_text_still_one_message() {
    let calls = vec![
        ToolCall {
            name: "a".to_string(),
            arguments: serde_json::json!({}),
            id: Some("c1".to_string()),
        },
        ToolCall {
            name: "b".to_string(),
            arguments: serde_json::json!({}),
            id: Some("c2".to_string()),
        },
    ];
    let messages =
        AcpServer::create_assistant_tool_call_messages("checking both", &calls, None, false, None);
    assert_eq!(messages.len(), 1);
    match &messages[0] {
        Message::Assistant(a) => match &a.content {
            LanguageModelResponseContentType::ReasonedResponse { text, tool_calls, .. } => {
                assert_eq!(text, "checking both");
                assert_eq!(tool_calls.len(), 2);
            }
            other => panic!("expected ReasonedResponse, got {other:?}"),
        },
        _ => panic!("expected an assistant message"),
    }
}

#[test]
fn test_assistant_tool_call_messages_preserve_reasoning() {
    // Thinking models (DeepSeek) require reasoning_content to be replayed
    // with the tool call, collapsed into one ReasonedResponse message.
    let calls = vec![ToolCall {
        name: "file_glob".to_string(),
        arguments: serde_json::json!({ "pattern": "**/*jvm*" }),
        id: Some("call-r1".to_string()),
    }];
    let messages = AcpServer::create_assistant_tool_call_messages(
        "Let me search.",
        &calls,
        Some("The user wants jvm files, so I will glob."),
        false,
        None,
    );

    // Reasoning collapses text + tool calls into a single assistant message.
    assert_eq!(messages.len(), 1);
    match &messages[0] {
        Message::Assistant(a) => match &a.content {
            LanguageModelResponseContentType::ReasonedResponse {
                reasoning,
                text,
                tool_calls,
                ..
            } => {
                assert_eq!(reasoning, "The user wants jvm files, so I will glob.");
                assert_eq!(text, "Let me search.");
                assert_eq!(tool_calls.len(), 1);
                assert_eq!(tool_calls[0].tool.id, "call-r1");
                assert_eq!(tool_calls[0].tool.name, "file_glob");
            }
            other => panic!("expected ReasonedResponse, got {other:?}"),
        },
        _ => panic!("expected an assistant message"),
    }
}

#[test]
fn a_provider_replay_forces_the_message_shape_that_can_carry_it() {
    let calls = vec![ToolCall {
        name: "t".into(),
        arguments: serde_json::json!({}),
        id: Some("c1".into()),
    }];
    let replay = drift_core::ProviderReplay {
        provider: "p".into(),
        model: "m".into(),
        items: vec![serde_json::json!({"type": "reasoning", "encrypted_content": "x"})],
    };
    let with =
        AcpServer::create_assistant_tool_call_messages("", &calls, None, false, Some(&replay));
    assert_eq!(with.len(), 1);
    match &with[0] {
        Message::Assistant(a) => match &a.content {
            LanguageModelResponseContentType::ReasonedResponse { extensions, .. } => {
                assert_eq!(*extensions.get::<drift_core::ProviderReplay>(), replay);
            }
            other => panic!("expected ReasonedResponse, got {other:?}"),
        },
        other => panic!("expected assistant, got {other:?}"),
    }
    let without = AcpServer::create_assistant_tool_call_messages("", &calls, None, false, None);
    assert!(matches!(
        &without[0],
        Message::Assistant(a) if matches!(a.content, LanguageModelResponseContentType::ToolCall(_))
    ));
}

#[test]
fn requires_reasoning_content_forces_reasoned_response_even_without_reasoning() {
    // DeepSeek's thinking mode rejects a replayed assistant message that
    // omits `reasoning_content` entirely, even on a turn that produced
    // none. When `requires_reasoning_content` is set, a single call with
    // no reasoning must still collapse into a `ReasonedResponse` (which
    // always serializes the field, empty or not) rather than the plain
    // `ToolCall` shape.
    let calls = vec![ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "NYC" }),
        id: Some("call-dr1".to_string()),
    }];
    let messages = AcpServer::create_assistant_tool_call_messages("", &calls, None, true, None);

    assert_eq!(messages.len(), 1, "must collapse into one ReasonedResponse message");
    match &messages[0] {
        Message::Assistant(a) => match &a.content {
            LanguageModelResponseContentType::ReasonedResponse {
                reasoning, tool_calls, ..
            } => {
                assert_eq!(reasoning, "", "reasoning field must be present (empty)");
                assert_eq!(tool_calls.len(), 1);
                assert_eq!(tool_calls[0].tool.id, "call-dr1");
            }
            other => panic!("expected ReasonedResponse, got {other:?}"),
        },
        _ => panic!("expected an assistant message"),
    }
}

#[test]
fn requires_reasoning_content_false_keeps_the_simple_shape() {
    // Sanity check that the flag is opt-in: providers that don't require
    // the field keep the existing lean ToolCall-only shape.
    let calls = vec![ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "NYC" }),
        id: Some("call-dr2".to_string()),
    }];
    let messages = AcpServer::create_assistant_tool_call_messages("", &calls, None, false, None);

    assert_eq!(messages.len(), 1);
    match &messages[0] {
        Message::Assistant(a) => match &a.content {
            LanguageModelResponseContentType::ToolCall(info) => {
                assert_eq!(info.tool.id, "call-dr2");
            }
            other => panic!("expected plain ToolCall, got {other:?}"),
        },
        _ => panic!("expected an assistant message"),
    }
}
