//! Tests for the Conversation stateful LLM interaction module.

use drift_core::SessionContext;
use std::collections::HashMap;
use std::sync::Arc;

use drift_provider::{GenerateResponse, MockProvider, TextGenerator};
use drift_script::BindingProvider;
use drift_script::Environment;
use drift_script::value::DriftValue;
use drift_script_ai::LlmBinding;
use drift_script_ai::conversation::{Conversation, ConversationMessage};
use drift_tools::{Tool, ToolRegistry};
use tokio::sync::Mutex;

#[tokio::test]
async fn test_conversation_new_creates_empty_history() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let history = conv.history().await;
    assert!(history.is_empty());
}

#[tokio::test]
async fn test_conversation_with_max_iterations() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::with_max_iterations(Arc::new(Mutex::new(mock)), 5);

    let history = conv.history().await;
    assert!(history.is_empty());
}

#[tokio::test]
async fn test_conversation_append_adds_to_history() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append("user", "Hello!").await;
    conv.append("assistant", "Hi there!").await;

    let history = conv.history().await;
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].role, "user");
    assert_eq!(history[0].content, "Hello!");
    assert_eq!(history[1].role, "assistant");
    assert_eq!(history[1].content, "Hi there!");
}

#[tokio::test]
async fn test_conversation_clear_empties_history() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append("user", "Hello!").await;
    conv.append("assistant", "Hi!").await;
    assert_eq!(conv.history().await.len(), 2);

    conv.clear().await;
    assert!(conv.history().await.is_empty());
}

#[tokio::test]
async fn test_conversation_send_string_input() {
    let responses = vec![GenerateResponse {
        text: "Hello from mock!".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let result = conv.send(DriftValue::String(Arc::new("Hi!".to_string())), None).await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "Hello from mock!");
            }
            if let DriftValue::Bool(finished) = obj.get("finished").unwrap() {
                assert!(*finished);
            }
        }
        _ => panic!("Expected Object result"),
    }

    let history = conv.history().await;
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].role, "user");
    assert_eq!(history[0].content, "Hi!");
    assert_eq!(history[1].role, "assistant");
    assert_eq!(history[1].content, "Hello from mock!");
}

#[tokio::test]
async fn test_conversation_send_messages_array() {
    let responses = vec![GenerateResponse {
        text: "I'm doing well, thanks!".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let mut msg_obj = HashMap::new();
    msg_obj.insert("role".to_string(), DriftValue::String(Arc::new("user".to_string())));
    msg_obj.insert("content".to_string(), DriftValue::String(Arc::new("How are you?".to_string())));

    let result = conv.send(DriftValue::Array(vec![DriftValue::Object(msg_obj)]), None).await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "I'm doing well, thanks!");
            }
        }
        _ => panic!("Expected Object result"),
    }

    let history = conv.history().await;
    assert_eq!(history.len(), 2);
}

#[tokio::test]
async fn test_conversation_send_invalid_input_returns_error() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let result = conv.send(DriftValue::Number(42.0), None).await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                assert!(!*success);
            }
            assert!(obj.contains_key("error"));
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_multiple_send_maintains_history() {
    let responses = vec![
        GenerateResponse {
            text: "Hello!".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "How can I help?".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.send(DriftValue::String(Arc::new("Hi!".to_string())), None).await;
    conv.send(DriftValue::String(Arc::new("What can you do?".to_string())), None).await;

    let history = conv.history().await;
    assert_eq!(history.len(), 4);
    assert_eq!(history[0].role, "user");
    assert_eq!(history[0].content, "Hi!");
    assert_eq!(history[1].role, "assistant");
    assert_eq!(history[1].content, "Hello!");
    assert_eq!(history[2].role, "user");
    assert_eq!(history[2].content, "What can you do?");
    assert_eq!(history[3].role, "assistant");
    assert_eq!(history[3].content, "How can I help?");
}

#[tokio::test]
async fn test_conversation_send_with_tool_calls() {
    let tool_call = drift_provider::ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "NYC" }),
        id: Some("call-123".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: "Let me check the weather.".to_string(),
            tool_calls: vec![tool_call],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "The weather in NYC is sunny.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let result = conv
        .send(
            DriftValue::String(Arc::new("What's the weather?".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new("get_weather".to_string()))])),
        )
        .await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "The weather in NYC is sunny.");
            }
            if let DriftValue::Number(iterations) = obj.get("iterations").unwrap() {
                assert_eq!(*iterations, 1.0);
            }
        }
        _ => panic!("Expected Object result"),
    }

    let history = conv.history().await;
    assert!(history.len() >= 4);
}

#[tokio::test]
async fn test_conversation_continues_when_aisdk_reports_finished_with_tool_calls() {
    // Regression: the aisdk providers run each turn with `stop_when(|_| true)`,
    // so aisdk always reports `StopReason::Hook` (is_finished == true) right
    // after executing the requested tools — even though more turns are needed.
    // The loop must NOT treat is_finished as terminal while tool calls are
    // present; it must feed the real tool output back and take another turn so
    // the model can reason over it. (Previously `|| is_finished` broke the loop
    // immediately, leaving the model blind to its own tool output.)
    let tool_call = drift_provider::ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "NYC" }),
        id: Some("call-123".to_string()),
    };
    let tool_result = drift_provider::ToolResult {
        name: "get_weather".to_string(),
        content: serde_json::json!("72F and sunny"),
        is_error: false,
        id: Some("call-123".to_string()),
    };
    let responses = vec![
        // Mimics the aisdk path: tool call returned AND is_finished == true,
        // with the real result already executed/populated by aisdk.
        GenerateResponse {
            text: String::new(),
            tool_calls: vec![tool_call],
            tool_results: vec![tool_result],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "The weather in NYC is 72F and sunny.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let result = conv
        .send(
            DriftValue::String(Arc::new("What's the weather?".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new("get_weather".to_string()))])),
        )
        .await;

    match result {
        DriftValue::Object(obj) => {
            // A second turn must have happened: final text comes from response 2.
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "The weather in NYC is 72F and sunny.");
            } else {
                panic!("expected text string");
            }
            if let DriftValue::Number(iterations) = obj.get("iterations").unwrap() {
                assert_eq!(*iterations, 1.0, "loop must have iterated once before finishing");
            }
        }
        _ => panic!("Expected Object result"),
    }

    // The real tool output must be in history, not just the assistant turns.
    let history = conv.history().await;
    let has_tool_output = history.iter().any(|m| m.content.contains("72F and sunny"));
    assert!(has_tool_output, "real tool output was never fed back into history");
}

#[tokio::test]
async fn test_conversation_feeds_real_tool_results_into_history() {
    // When the provider returns executed tool results, the conversation loop
    // must feed the actual tool output back to the LLM, NOT a placeholder
    // that merely echoes the call arguments.
    let tool_call = drift_provider::ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "NYC" }),
        id: Some("call-123".to_string()),
    };
    let tool_result = drift_provider::ToolResult {
        name: "get_weather".to_string(),
        content: serde_json::json!("72F and sunny"),
        is_error: false,
        id: Some("call-123".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: "Let me check the weather.".to_string(),
            tool_calls: vec![tool_call],
            tool_results: vec![tool_result],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "The weather in NYC is sunny.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.send(
        DriftValue::String(Arc::new("What's the weather?".to_string())),
        Some(DriftValue::Array(vec![DriftValue::String(Arc::new("get_weather".to_string()))])),
    )
    .await;

    let history = conv.history().await;
    let tool_msg =
        history.iter().find(|m| m.role == "tool").expect("expected a tool-role message in history");
    assert!(
        tool_msg.content.contains("72F and sunny"),
        "tool message must carry the real tool output, got: {}",
        tool_msg.content
    );
    assert!(
        !tool_msg.content.contains("called with arguments"),
        "tool message must not be the placeholder echo, got: {}",
        tool_msg.content
    );
}

#[tokio::test]
async fn test_conversation_tool_result_preserves_id_and_name() {
    // Strict providers (Anthropic/OpenAI) reject a tool result whose id does not
    // match the originating tool_use/tool_call id. The conversation must persist
    // the tool call's id and name onto the tool-role history message so that
    // build_history_messages can re-emit them on the next turn.
    let tool_call = drift_provider::ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "NYC" }),
        id: Some("call-xyz".to_string()),
    };
    let tool_result = drift_provider::ToolResult {
        name: "get_weather".to_string(),
        content: serde_json::json!("72F and sunny"),
        is_error: false,
        id: Some("call-xyz".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: "Let me check the weather.".to_string(),
            tool_calls: vec![tool_call],
            tool_results: vec![tool_result],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "The weather in NYC is sunny.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.send(
        DriftValue::String(Arc::new("What's the weather?".to_string())),
        Some(DriftValue::Array(vec![DriftValue::String(Arc::new("get_weather".to_string()))])),
    )
    .await;

    let history = conv.history().await;
    let tool_msg =
        history.iter().find(|m| m.role == "tool").expect("expected a tool-role message in history");
    assert_eq!(
        tool_msg.tool_call_id.as_deref(),
        Some("call-xyz"),
        "tool message must carry the originating tool call id"
    );
    assert_eq!(
        tool_msg.tool_name.as_deref(),
        Some("get_weather"),
        "tool message must carry the originating tool name"
    );
}

#[tokio::test]
async fn test_conversation_error_tool_result_marked_in_history() {
    let tool_call = drift_provider::ToolCall {
        name: "broken_tool".to_string(),
        arguments: serde_json::json!({}),
        id: Some("call-err".to_string()),
    };
    let tool_result = drift_provider::ToolResult {
        name: "broken_tool".to_string(),
        content: serde_json::json!("permission denied"),
        is_error: true,
        id: Some("call-err".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: "Trying the tool.".to_string(),
            tool_calls: vec![tool_call],
            tool_results: vec![tool_result],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "It failed.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.send(
        DriftValue::String(Arc::new("Use the broken tool".to_string())),
        Some(DriftValue::Array(vec![DriftValue::String(Arc::new("broken_tool".to_string()))])),
    )
    .await;

    let history = conv.history().await;
    let tool_msg = history.iter().find(|m| m.role == "tool").expect("expected a tool-role message");
    assert!(
        tool_msg.content.contains("failed"),
        "error result must be flagged: {}",
        tool_msg.content
    );
    assert!(tool_msg.content.contains("permission denied"));
}

#[tokio::test]
async fn test_conversation_max_iterations_stops_loop() {
    let tool_call = drift_provider::ToolCall {
        name: "loop_tool".to_string(),
        arguments: serde_json::json!({}),
        id: Some("call-1".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: "Calling tool...".to_string(),
            tool_calls: vec![tool_call.clone()],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "Calling tool again...".to_string(),
            tool_calls: vec![tool_call.clone()],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "Calling tool again...".to_string(),
            tool_calls: vec![tool_call.clone()],
            is_finished: false,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_max_iterations(Arc::new(Mutex::new(mock)), 2);

    let result = conv
        .send(
            DriftValue::String(Arc::new("Start loop".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new("loop_tool".to_string()))])),
        )
        .await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::Bool(finished) = obj.get("finished").unwrap() {
                assert!(!*finished);
            }
            if let DriftValue::Number(iterations) = obj.get("iterations").unwrap() {
                assert_eq!(*iterations, 2.0);
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_llm_conversation_binding_exists() {
    let responses = vec![GenerateResponse {
        text: "Hello!".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let binding = LlmBinding::with_mock(responses);
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    match llm_obj {
        DriftValue::Object(obj) => {
            assert!(obj.contains_key("conversation"));
        }
        _ => panic!("Expected Object for llm"),
    }
}

#[tokio::test]
async fn test_llm_conversation_binding_returns_conversation_object() {
    let responses = vec![GenerateResponse {
        text: "Hello!".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let binding = LlmBinding::with_mock(responses);
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    if let DriftValue::Object(obj) = llm_obj {
        let conv_fn = obj.get("conversation").unwrap();
        if let DriftValue::NativeFunction(f) = conv_fn {
            let result = f(vec![]).await;
            match result {
                DriftValue::Object(conv_obj) => {
                    assert!(conv_obj.contains_key("send"));
                    assert!(conv_obj.contains_key("append"));
                    assert!(conv_obj.contains_key("history"));
                    assert!(conv_obj.contains_key("clear"));
                }
                _ => panic!("Expected Object result from conversation()"),
            }
        }
    }
}

#[tokio::test]
async fn test_conversation_object_send_works() {
    let responses = vec![GenerateResponse {
        text: "Hello from binding!".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let binding = LlmBinding::with_mock(responses);
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    if let DriftValue::Object(obj) = llm_obj {
        let conv_fn = obj.get("conversation").unwrap();
        if let DriftValue::NativeFunction(f) = conv_fn {
            let conv_result = f(vec![]).await;
            if let DriftValue::Object(conv_obj) = conv_result {
                let send_fn = conv_obj.get("send").unwrap();
                if let DriftValue::NativeFunction(send) = send_fn {
                    let result = send(vec![DriftValue::String(Arc::new("Hi!".to_string()))]).await;
                    match result {
                        DriftValue::Object(res_obj) => {
                            if let DriftValue::String(text) = res_obj.get("text").unwrap() {
                                assert_eq!(text.as_ref(), "Hello from binding!");
                            }
                        }
                        _ => panic!("Expected Object result"),
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn test_conversation_object_append_and_history() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let binding = LlmBinding::with_shared(Arc::new(Mutex::new(mock)));
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    if let DriftValue::Object(obj) = llm_obj {
        let conv_fn = obj.get("conversation").unwrap();
        if let DriftValue::NativeFunction(f) = conv_fn {
            let conv_result = f(vec![]).await;
            if let DriftValue::Object(conv_obj) = conv_result {
                let append_fn = conv_obj.get("append").unwrap();
                if let DriftValue::NativeFunction(append) = append_fn {
                    let result = append(vec![
                        DriftValue::String(Arc::new("user".to_string())),
                        DriftValue::String(Arc::new("Test message".to_string())),
                    ])
                    .await;
                    match result {
                        DriftValue::Object(res_obj) => {
                            if let DriftValue::Bool(success) = res_obj.get("success").unwrap() {
                                assert!(*success);
                            }
                        }
                        _ => panic!("Expected Object result"),
                    }
                }

                let history_fn = conv_obj.get("history").unwrap();
                if let DriftValue::NativeFunction(history) = history_fn {
                    let result = history(vec![]).await;
                    match result {
                        DriftValue::Array(history_arr) => {
                            assert_eq!(history_arr.len(), 1);
                        }
                        _ => panic!("Expected Array result"),
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn test_conversation_object_clear() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let binding = LlmBinding::with_shared(Arc::new(Mutex::new(mock)));
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    if let DriftValue::Object(obj) = llm_obj {
        let conv_fn = obj.get("conversation").unwrap();
        if let DriftValue::NativeFunction(f) = conv_fn {
            let conv_result = f(vec![]).await;
            if let DriftValue::Object(conv_obj) = conv_result {
                let append_fn = conv_obj.get("append").unwrap();
                if let DriftValue::NativeFunction(append) = append_fn {
                    append(vec![
                        DriftValue::String(Arc::new("user".to_string())),
                        DriftValue::String(Arc::new("Test".to_string())),
                    ])
                    .await;
                }

                let clear_fn = conv_obj.get("clear").unwrap();
                if let DriftValue::NativeFunction(clear) = clear_fn {
                    let result = clear(vec![]).await;
                    match result {
                        DriftValue::Object(res_obj) => {
                            if let DriftValue::Bool(success) = res_obj.get("success").unwrap() {
                                assert!(*success);
                            }
                        }
                        _ => panic!("Expected Object result"),
                    }
                }

                let history_fn = conv_obj.get("history").unwrap();
                if let DriftValue::NativeFunction(history) = history_fn {
                    let result = history(vec![]).await;
                    match result {
                        DriftValue::Array(history_arr) => {
                            assert!(history_arr.is_empty());
                        }
                        _ => panic!("Expected Array result"),
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn test_conversation_object_append_invalid_args() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let binding = LlmBinding::with_shared(Arc::new(Mutex::new(mock)));
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    if let DriftValue::Object(obj) = llm_obj {
        let conv_fn = obj.get("conversation").unwrap();
        if let DriftValue::NativeFunction(f) = conv_fn {
            let conv_result = f(vec![]).await;
            if let DriftValue::Object(conv_obj) = conv_result {
                let append_fn = conv_obj.get("append").unwrap();
                if let DriftValue::NativeFunction(append) = append_fn {
                    let result = append(vec![DriftValue::Number(42.0)]).await;
                    match result {
                        DriftValue::Object(res_obj) => {
                            if let DriftValue::Bool(success) = res_obj.get("success").unwrap() {
                                assert!(!*success);
                            }
                            assert!(res_obj.contains_key("error"));
                        }
                        _ => panic!("Expected Object result"),
                    }
                }
            }
        }
    }
}

#[test]
fn test_conversation_message_new() {
    let msg = ConversationMessage::new("user", "Hello");
    assert_eq!(msg.role, "user");
    assert_eq!(msg.content, "Hello");
}

#[tokio::test]
async fn test_conversation_clone_shares_history() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv1 = Conversation::new(Arc::new(Mutex::new(mock)));
    let conv2 = conv1.clone();

    conv1.append("user", "Test message").await;

    let history1 = conv1.history().await;
    let history2 = conv2.history().await;
    assert_eq!(history1.len(), 1);
    assert_eq!(history2.len(), 1);
    assert_eq!(history1[0].content, history2[0].content);
}

struct WeatherTool;

impl Tool for WeatherTool {
    fn name(&self) -> &str {
        "get_weather"
    }

    fn description(&self) -> &str {
        "Get the current weather for a city"
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let city = input.get("city").and_then(|v| v.as_str()).unwrap_or("unknown");
        Ok(serde_json::json!({ "city": city, "temperature": "72F", "condition": "sunny" }))
    }
}

struct CalculatorTool;

impl Tool for CalculatorTool {
    fn name(&self) -> &str {
        "calculator"
    }

    fn description(&self) -> &str {
        "Perform arithmetic calculations"
    }

    fn execute(
        &self,
        input: &serde_json::Value,
        _ctx: &SessionContext,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
        let a = input.get("a").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let b = input.get("b").and_then(|v| v.as_f64()).unwrap_or(0.0);
        Ok(serde_json::json!({ "result": a + b }))
    }
}

#[tokio::test]
async fn test_conversation_with_registry_resolves_tools() {
    let mut registry = ToolRegistry::new();
    registry.register("get_weather", WeatherTool);
    registry.register("calculator", CalculatorTool);
    let registry = Arc::new(Mutex::new(registry));

    let tool_call = drift_provider::ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "NYC" }),
        id: Some("call-456".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: "Let me check the weather.".to_string(),
            tool_calls: vec![tool_call],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "The weather in NYC is sunny and 72F.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_registry(Arc::new(Mutex::new(mock)), Some(registry));

    let result = conv
        .send(
            DriftValue::String(Arc::new("What's the weather in NYC?".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new("get_weather".to_string()))])),
        )
        .await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "The weather in NYC is sunny and 72F.");
            }
            if let DriftValue::Number(iterations) = obj.get("iterations").unwrap() {
                assert_eq!(*iterations, 1.0);
            }
        }
        _ => panic!("Expected Object result"),
    }

    let history = conv.history().await;
    assert!(history.len() >= 4);
    // The provider returned a tool call with no executed result, so the
    // conversation must execute the tool via the registry and feed the real
    // output back — not a placeholder echo of the arguments.
    let tool_msg =
        history.iter().find(|m| m.role == "tool").expect("expected a tool-role message in history");
    assert!(
        tool_msg.content.contains("72F") && tool_msg.content.contains("sunny"),
        "tool message must carry executed tool output, got: {}",
        tool_msg.content
    );
    assert!(
        !tool_msg.content.contains("called with arguments"),
        "tool message must not be the placeholder echo, got: {}",
        tool_msg.content
    );
}

#[tokio::test]
async fn test_conversation_with_registry_filters_tools() {
    let mut registry = ToolRegistry::new();
    registry.register("get_weather", WeatherTool);
    registry.register("calculator", CalculatorTool);
    let registry = Arc::new(Mutex::new(registry));

    let responses = vec![GenerateResponse {
        text: "I only have weather info.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_registry(Arc::new(Mutex::new(mock)), Some(registry));

    let result = conv
        .send(
            DriftValue::String(Arc::new("What's the weather?".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new("get_weather".to_string()))])),
        )
        .await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "I only have weather info.");
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_without_registry_no_tools_resolved() {
    let tool_call = drift_provider::ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "NYC" }),
        id: Some("call-789".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: "I need to check the weather.".to_string(),
            tool_calls: vec![tool_call],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "The weather is sunny.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let result = conv
        .send(
            DriftValue::String(Arc::new("Weather?".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new("get_weather".to_string()))])),
        )
        .await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::Number(iterations) = obj.get("iterations").unwrap() {
                assert_eq!(*iterations, 1.0);
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_with_registry_nonexistent_tool() {
    let mut registry = ToolRegistry::new();
    registry.register("get_weather", WeatherTool);
    let registry = Arc::new(Mutex::new(registry));

    let responses = vec![GenerateResponse {
        text: "I don't have that tool.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_registry(Arc::new(Mutex::new(mock)), Some(registry));

    let result = conv
        .send(
            DriftValue::String(Arc::new("Use unknown tool".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new(
                "nonexistent_tool".to_string(),
            ))])),
        )
        .await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "I don't have that tool.");
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_with_max_iterations_and_registry() {
    let mut registry = ToolRegistry::new();
    registry.register("get_weather", WeatherTool);
    let registry = Arc::new(Mutex::new(registry));

    let tool_call = drift_provider::ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({}),
        id: Some("call-loop".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: "Checking...".to_string(),
            tool_calls: vec![tool_call.clone()],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "Still checking...".to_string(),
            tool_calls: vec![tool_call],
            is_finished: false,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_max_iterations_and_registry(
        Arc::new(Mutex::new(mock)),
        2,
        Some(registry),
    );

    let result = conv
        .send(
            DriftValue::String(Arc::new("Weather loop".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new("get_weather".to_string()))])),
        )
        .await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::Bool(finished) = obj.get("finished").unwrap() {
                assert!(!*finished);
            }
            if let DriftValue::Number(iterations) = obj.get("iterations").unwrap() {
                assert_eq!(*iterations, 2.0);
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_llm_binding_with_tool_registry_passes_to_conversation() {
    let mut registry = ToolRegistry::new();
    registry.register("get_weather", WeatherTool);
    let registry = Arc::new(Mutex::new(registry));

    let tool_call = drift_provider::ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "LA" }),
        id: Some("call-binding".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: "Checking weather...".to_string(),
            tool_calls: vec![tool_call],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "LA is 80F and clear.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let binding = LlmBinding::with_tool_registry(Arc::new(Mutex::new(mock)), registry);
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    if let DriftValue::Object(obj) = llm_obj {
        let conv_fn = obj.get("conversation").unwrap();
        if let DriftValue::NativeFunction(f) = conv_fn {
            let conv_result = f(vec![]).await;
            if let DriftValue::Object(conv_obj) = conv_result {
                let send_fn = conv_obj.get("send").unwrap();
                if let DriftValue::NativeFunction(send) = send_fn {
                    let result = send(vec![
                        DriftValue::String(Arc::new("Weather in LA?".to_string())),
                        DriftValue::Array(vec![DriftValue::String(Arc::new(
                            "get_weather".to_string(),
                        ))]),
                    ])
                    .await;
                    match result {
                        DriftValue::Object(res_obj) => {
                            if let DriftValue::String(text) = res_obj.get("text").unwrap() {
                                assert_eq!(text.as_ref(), "LA is 80F and clear.");
                            }
                            if let DriftValue::Number(iterations) =
                                res_obj.get("iterations").unwrap()
                            {
                                assert_eq!(*iterations, 1.0);
                            }
                        }
                        _ => panic!("Expected Object result"),
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn test_conversation_parse_tools_empty_names_returns_none() {
    let mut registry = ToolRegistry::new();
    registry.register("get_weather", WeatherTool);
    let registry = Arc::new(Mutex::new(registry));

    let responses = vec![GenerateResponse {
        text: "No tools specified.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_registry(Arc::new(Mutex::new(mock)), Some(registry));

    let result = conv
        .send(DriftValue::String(Arc::new("Hello".to_string())), Some(DriftValue::Array(vec![])))
        .await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "No tools specified.");
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_parse_tools_non_string_names_ignored() {
    let mut registry = ToolRegistry::new();
    registry.register("get_weather", WeatherTool);
    let registry = Arc::new(Mutex::new(registry));

    let responses = vec![GenerateResponse {
        text: "No valid tool names.".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_registry(Arc::new(Mutex::new(mock)), Some(registry));

    let result = conv
        .send(
            DriftValue::String(Arc::new("Hello".to_string())),
            Some(DriftValue::Array(vec![DriftValue::Number(42.0)])),
        )
        .await;

    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "No valid tool names.");
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_message_has_id_and_timestamp() {
    let msg = ConversationMessage::new("user", "Hello");
    assert!(!msg.id.is_empty());
    assert!(msg.timestamp > 0);
    assert!(msg.compactable);
}

#[tokio::test]
async fn test_conversation_message_with_compactable_false() {
    let msg = ConversationMessage::with_compactable("system", "Important", false);
    assert!(!msg.compactable);
}

#[tokio::test]
async fn test_conversation_messages_returns_full_fields() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append("user", "Hello").await;

    let messages = conv.history().await;
    assert_eq!(messages.len(), 1);
    assert!(!messages[0].id.is_empty());
    assert_eq!(messages[0].role, "user");
    assert_eq!(messages[0].content, "Hello");
    assert!(messages[0].compactable);
    assert!(messages[0].timestamp > 0);
}

#[tokio::test]
async fn test_conversation_mark_uncompactable() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append("user", "Important context").await;
    let id = conv.history().await[0].id.clone();

    assert!(conv.mark_uncompactable(&id).await);
    assert!(!conv.history().await[0].compactable);
}

#[tokio::test]
async fn test_conversation_mark_compactable() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append_with_opts("system", "Config", false).await;
    let id = conv.history().await[0].id.clone();

    assert!(conv.mark_compactable(&id).await);
    assert!(conv.history().await[0].compactable);
}

#[tokio::test]
async fn test_conversation_mark_nonexistent_returns_false() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    assert!(!conv.mark_uncompactable("nonexistent").await);
    assert!(!conv.mark_compactable("nonexistent").await);
}

#[tokio::test]
async fn test_conversation_context_usage() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append("user", "Hello world").await;
    conv.append("assistant", "Hi there").await;

    let (count, tokens) = conv.context_usage().await;
    assert_eq!(count, 2);
    assert!(tokens > 0);
}

#[tokio::test]
async fn test_conversation_compact_preserves_uncompactable() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    // Add 15 messages
    for i in 0..15 {
        conv.append("user", format!("Message {}", i)).await;
    }

    // Mark first as uncompactable
    let id = conv.history().await[0].id.clone();
    conv.mark_uncompactable(&id).await;

    // Compact keeping last 5
    let compacted = conv.compact(5, true).await;
    assert!(compacted > 0);

    let history = conv.history().await;
    // Should have: uncompactable msg + summary system msg + last 5 msgs
    assert!(history.len() < 15);
    assert!(history.iter().any(|m| m.id == id));
}

#[tokio::test]
async fn test_conversation_compact_keeps_system_when_requested() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append("system", "You are helpful").await;
    for i in 0..15 {
        conv.append("user", format!("Message {}", i)).await;
    }

    let compacted = conv.compact(5, true).await;
    assert!(compacted > 0);

    let history = conv.history().await;
    assert!(history.iter().any(|m| m.role == "system" && m.content == "You are helpful"));
}

#[tokio::test]
async fn test_conversation_compact_removes_system_when_not_requested() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append("system", "Old system").await;
    for i in 0..15 {
        conv.append("user", format!("Message {}", i)).await;
    }

    let compacted = conv.compact(5, false).await;
    assert!(compacted > 0);

    let history = conv.history().await;
    // The old system message should be compacted (not preserved)
    let old_systems: Vec<_> =
        history.iter().filter(|m| m.role == "system" && m.content == "Old system").collect();
    assert!(old_systems.is_empty());
}

#[tokio::test]
async fn test_conversation_compact_noop_when_few_messages() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append("user", "Hello").await;
    conv.append("assistant", "Hi").await;

    let compacted = conv.compact(10, true).await;
    assert_eq!(compacted, 0);
    assert_eq!(conv.history().await.len(), 2);
}

#[tokio::test]
async fn test_conversation_compact_does_not_orphan_tool_result_from_tool_call() {
    // Compaction must never keep a `tool` result while dropping the assistant
    // `tool_use` that produced it — strict providers (Anthropic/OpenAI) reject a
    // tool_result whose id has no preceding tool_use with HTTP 400. The
    // assistant-with-tool_calls and its following tool message form an atomic
    // group: either both are kept or both are compacted.
    let tool_call = drift_provider::ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "NYC" }),
        id: Some("call-grp".to_string()),
    };
    let tool_result = drift_provider::ToolResult {
        name: "get_weather".to_string(),
        content: serde_json::json!("72F and sunny"),
        is_error: false,
        id: Some("call-grp".to_string()),
    };
    let responses = vec![
        GenerateResponse {
            text: "Checking the weather.".to_string(),
            tool_calls: vec![tool_call],
            tool_results: vec![tool_result],
            is_finished: false,
            ..Default::default()
        },
        GenerateResponse {
            text: "It is sunny.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    // History becomes: [user, assistant(tool_calls=call-grp), tool(call-grp), assistant(final)].
    conv.send(
        DriftValue::String(Arc::new("What's the weather?".to_string())),
        Some(DriftValue::Array(vec![DriftValue::String(Arc::new("get_weather".to_string()))])),
    )
    .await;
    assert_eq!(conv.history().await.len(), 4);

    // keep_recent = 2 puts the recency boundary between the assistant tool_use
    // (index 1) and its tool result (index 2) — the exact split that orphaned a
    // result before the grouping fix.
    let compacted = conv.compact(2, true).await;
    assert!(compacted > 0, "expected some messages to be compacted");

    let history = conv.history().await;
    // Every surviving tool result must have a surviving assistant tool_call with
    // the same id ahead of it.
    for (i, msg) in history.iter().enumerate() {
        if msg.role == "tool" {
            let id = msg.tool_call_id.clone().unwrap_or_default();
            let has_matching_call = history[..i].iter().any(|m| {
                m.role == "assistant"
                    && m.tool_calls.as_ref().is_some_and(|tcs| tcs.iter().any(|tc| tc.id == id))
            });
            assert!(
                has_matching_call,
                "tool result {id} was orphaned: its assistant tool_use was compacted away"
            );
        }
    }
}

#[tokio::test]
async fn test_conversation_set_context_limit() {
    let responses = vec![GenerateResponse {
        text: "OK".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    // Add messages that exceed a small limit
    for i in 0..30 {
        conv.append("user", format!("Message {} with content to increase token count", i)).await;
    }

    // Set limit very low so auto-compact triggers
    conv.set_context_limit(5).await;

    let result = conv.send(DriftValue::String(Arc::new("Hi".to_string())), None).await;
    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::Bool(compacted) = obj.get("compacted").unwrap() {
                assert!(*compacted, "Should have auto-compacted due to low context limit");
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_send_empty_array_uses_history() {
    let responses = vec![GenerateResponse {
        text: "Response from history".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append("user", "Previous message").await;

    let result = conv.send(DriftValue::Array(vec![]), None).await;
    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "Response from history");
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_send_null_uses_history() {
    let responses = vec![GenerateResponse {
        text: "Using history".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.append("user", "Context message").await;

    let result = conv.send(DriftValue::Null, None).await;
    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::String(text) = obj.get("text").unwrap() {
                assert_eq!(text.as_ref(), "Using history");
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_send_response_has_compacted_field() {
    let responses = vec![GenerateResponse {
        text: "OK".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let result = conv.send(DriftValue::String(Arc::new("Hi".to_string())), None).await;
    match result {
        DriftValue::Object(obj) => {
            assert!(obj.contains_key("compacted"));
            if let DriftValue::Bool(compacted) = obj.get("compacted").unwrap() {
                assert!(!compacted);
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_auto_compact_on_context_limit() {
    let responses = vec![GenerateResponse {
        text: "Response".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    // Add many messages to exceed the low token limit
    for i in 0..50 {
        conv.append(
            "user",
            format!("This is message number {} with some content to use tokens", i),
        )
        .await;
    }

    // Set a very low context limit
    conv.set_context_limit(10).await;

    let result = conv.send(DriftValue::String(Arc::new("Hi".to_string())), None).await;
    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::Bool(compacted) = obj.get("compacted").unwrap() {
                assert!(*compacted);
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_conversation_object_has_cache_methods() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let binding = LlmBinding::with_shared(Arc::new(Mutex::new(mock)));
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    if let DriftValue::Object(obj) = llm_obj {
        let conv_fn = obj.get("conversation").unwrap();
        if let DriftValue::NativeFunction(f) = conv_fn {
            let conv_result = f(vec![]).await;
            if let DriftValue::Object(conv_obj) = conv_result {
                assert!(
                    conv_obj.contains_key("clearFileReadCache"),
                    "conversation object should have clearFileReadCache method"
                );
                assert!(
                    conv_obj.contains_key("fileReadCacheStats"),
                    "conversation object should have fileReadCacheStats method"
                );
            }
        }
    }
}

#[tokio::test]
async fn test_conversation_file_read_cache_stats() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let binding = LlmBinding::with_shared(Arc::new(Mutex::new(mock)));
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    if let DriftValue::Object(obj) = llm_obj {
        let conv_fn = obj.get("conversation").unwrap();
        if let DriftValue::NativeFunction(f) = conv_fn {
            let conv_result = f(vec![]).await;
            if let DriftValue::Object(conv_obj) = conv_result {
                let stats_fn = conv_obj.get("fileReadCacheStats").unwrap();
                if let DriftValue::NativeFunction(stats) = stats_fn {
                    let result = stats(vec![]).await;
                    match result {
                        DriftValue::Object(res_obj) => {
                            assert!(res_obj.contains_key("hits"), "stats should have hits field");
                            assert!(
                                res_obj.contains_key("misses"),
                                "stats should have misses field"
                            );
                            if let DriftValue::Number(hits) = res_obj.get("hits").unwrap() {
                                assert_eq!(*hits, 0.0, "initial hits should be 0");
                            }
                            if let DriftValue::Number(misses) = res_obj.get("misses").unwrap() {
                                assert_eq!(*misses, 0.0, "initial misses should be 0");
                            }
                        }
                        _ => panic!("Expected Object result from fileReadCacheStats"),
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn test_conversation_clear_file_read_cache() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let binding = LlmBinding::with_shared(Arc::new(Mutex::new(mock)));
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    if let DriftValue::Object(obj) = llm_obj {
        let conv_fn = obj.get("conversation").unwrap();
        if let DriftValue::NativeFunction(f) = conv_fn {
            let conv_result = f(vec![]).await;
            if let DriftValue::Object(conv_obj) = conv_result {
                let clear_fn = conv_obj.get("clearFileReadCache").unwrap();
                if let DriftValue::NativeFunction(clear) = clear_fn {
                    let result = clear(vec![]).await;
                    match result {
                        DriftValue::Object(res_obj) => {
                            if let DriftValue::Bool(success) = res_obj.get("success").unwrap() {
                                assert!(*success);
                            }
                        }
                        _ => panic!("Expected Object result from clearFileReadCache"),
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn test_conversation_cache_lifecycle_via_direct_methods() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let (hits, misses) = conv.file_read_cache_stats();
    assert_eq!(hits, 0);
    assert_eq!(misses, 0);

    conv.clear_file_read_cache();

    let (hits, misses) = conv.file_read_cache_stats();
    assert_eq!(hits, 0);
    assert_eq!(misses, 0);
}

#[tokio::test]
async fn test_conversation_object_has_read_method() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let binding = LlmBinding::with_shared(Arc::new(Mutex::new(mock)));
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    if let DriftValue::Object(obj) = llm_obj {
        let conv_fn = obj.get("conversation").unwrap();
        if let DriftValue::NativeFunction(f) = conv_fn {
            let conv_result = f(vec![]).await;
            if let DriftValue::Object(conv_obj) = conv_result {
                assert!(
                    conv_obj.contains_key("read"),
                    "conversation object should have read method"
                );
            }
        }
    }
}

#[tokio::test]
async fn test_conversation_read_contents() {
    let dir = std::env::temp_dir();
    let file_path = dir.join("drift_read_test.txt");
    std::fs::write(&file_path, b"line1\nline2\nline3\nline4\nline5\n").unwrap();

    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let result = conv.read(file_path.to_str().unwrap(), 2, 4).await;

    match result {
        DriftValue::Object(obj) => {
            assert!(matches!(obj.get("success"), Some(DriftValue::Bool(true))));
            let result_val = obj.get("result").unwrap();
            if let DriftValue::Object(res_obj) = result_val {
                if let DriftValue::String(content) = res_obj.get("content").unwrap() {
                    assert_eq!(content.as_ref(), "line2\nline3\nline4");
                }
                if let DriftValue::Number(total) = res_obj.get("total_lines").unwrap() {
                    assert_eq!(*total, 5.0);
                }
            }
        }
        _ => panic!("Expected Object result from read"),
    }

    std::fs::remove_file(&file_path).unwrap();
}

#[tokio::test]
async fn test_conversation_read_cache_hits() {
    let dir = std::env::temp_dir();
    let file_path = dir.join("drift_cache_hit_test.txt");
    std::fs::write(&file_path, b"line1\nline2\nline3\nline4\nline5\nline6\nline7\n").unwrap();

    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    // First read: cache miss, returns content (lines 1-5 inclusive = lines[0..5])
    let result1 = conv.read(file_path.to_str().unwrap(), 1, 5).await;
    match &result1 {
        DriftValue::Object(obj) => {
            assert!(matches!(obj.get("success"), Some(DriftValue::Bool(true))));
            let result_val = obj.get("result").unwrap();
            if let DriftValue::Object(res_obj) = result_val {
                assert!(!res_obj.contains_key("cached"), "first read should NOT be cached");
                if let DriftValue::String(content) = res_obj.get("content").unwrap() {
                    assert_eq!(content.as_ref(), "line1\nline2\nline3\nline4\nline5");
                }
            }
        }
        _ => panic!("Expected Object from first read"),
    }

    // Second read within range: cache hit, returns hint
    let result2 = conv.read(file_path.to_str().unwrap(), 2, 4).await;
    match &result2 {
        DriftValue::Object(obj) => {
            assert!(matches!(obj.get("success"), Some(DriftValue::Bool(true))));
            let result_val = obj.get("result").unwrap();
            if let DriftValue::Object(res_obj) = result_val {
                assert!(
                    res_obj.contains_key("cached"),
                    "second read within range should be cached"
                );
                if let DriftValue::Bool(cached) = res_obj.get("cached").unwrap() {
                    assert!(*cached);
                }
                if let DriftValue::String(content) = res_obj.get("content").unwrap() {
                    assert!(
                        content.contains("already read"),
                        "cache hit should return hint message"
                    );
                }
            }
        }
        _ => panic!("Expected Object from second read"),
    }

    std::fs::remove_file(&file_path).unwrap();
}

#[tokio::test]
async fn test_conversation_read_errors() {
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    // Non-existent file
    let result = conv.read("/nonexistent/file.rs", 1, 10).await;
    match result {
        DriftValue::Object(obj) => {
            if let DriftValue::Bool(success) = obj.get("success").unwrap() {
                assert!(!*success);
            }
            assert!(obj.contains_key("error"));
        }
        _ => panic!("Expected error Object"),
    }
}
