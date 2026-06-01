//! Tests for the Conversation stateful LLM interaction module.

use std::collections::HashMap;
use std::sync::Arc;

use drift_provider::{GenerateResponse, MockProvider, TextGenerator};
use drift_script::value::DriftValue;
use drift_script::BindingProvider;
use drift_script_ai::conversation::{Conversation, ConversationMessage};
use drift_script_ai::LlmBinding;
use drift_script::Environment;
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
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let result = conv
        .send(DriftValue::String(Arc::new("Hi!".to_string())), None)
        .await;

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
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let mut msg_obj = HashMap::new();
    msg_obj.insert(
        "role".to_string(),
        DriftValue::String(Arc::new("user".to_string())),
    );
    msg_obj.insert(
        "content".to_string(),
        DriftValue::String(Arc::new("How are you?".to_string())),
    );

    let result = conv
        .send(DriftValue::Array(vec![DriftValue::Object(msg_obj)]), None)
        .await;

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
            assert!(obj.get("error").is_some());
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
        },
        GenerateResponse {
            text: "How can I help?".to_string(),
            tool_calls: vec![],
            is_finished: true,
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    conv.send(DriftValue::String(Arc::new("Hi!".to_string())), None)
        .await;
    conv.send(
        DriftValue::String(Arc::new("What can you do?".to_string())),
        None,
    )
    .await;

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
        },
        GenerateResponse {
            text: "The weather in NYC is sunny.".to_string(),
            tool_calls: vec![],
            is_finished: true,
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let result = conv
        .send(
            DriftValue::String(Arc::new("What's the weather?".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new(
                "get_weather".to_string(),
            ))])),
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
        },
        GenerateResponse {
            text: "Calling tool again...".to_string(),
            tool_calls: vec![tool_call.clone()],
            is_finished: false,
        },
        GenerateResponse {
            text: "Calling tool again...".to_string(),
            tool_calls: vec![tool_call.clone()],
            is_finished: false,
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_max_iterations(Arc::new(Mutex::new(mock)), 2);

    let result = conv
        .send(
            DriftValue::String(Arc::new("Start loop".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new(
                "loop_tool".to_string(),
            ))])),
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
    }];
    let binding = LlmBinding::with_mock(responses);
    let env = Arc::new(Environment::new());
    binding.inject(&env);

    let llm_obj = env.get("llm").unwrap();
    match llm_obj {
        DriftValue::Object(obj) => {
            assert!(obj.get("conversation").is_some());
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
                    let result = send(vec![DriftValue::String(Arc::new(
                        "Hi!".to_string(),
                    ))])
                    .await;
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
                            assert!(res_obj.get("error").is_some());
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
        },
        GenerateResponse {
            text: "The weather in NYC is sunny and 72F.".to_string(),
            tool_calls: vec![],
            is_finished: true,
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_registry(
        Arc::new(Mutex::new(mock)),
        Some(registry),
    );

    let result = conv
        .send(
            DriftValue::String(Arc::new("What's the weather in NYC?".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new(
                "get_weather".to_string(),
            ))])),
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
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_registry(
        Arc::new(Mutex::new(mock)),
        Some(registry),
    );

    let result = conv
        .send(
            DriftValue::String(Arc::new("What's the weather?".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new(
                "get_weather".to_string(),
            ))])),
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
        },
        GenerateResponse {
            text: "The weather is sunny.".to_string(),
            tool_calls: vec![],
            is_finished: true,
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::new(Arc::new(Mutex::new(mock)));

    let result = conv
        .send(
            DriftValue::String(Arc::new("Weather?".to_string())),
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new(
                "get_weather".to_string(),
            ))])),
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
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_registry(
        Arc::new(Mutex::new(mock)),
        Some(registry),
    );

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
        },
        GenerateResponse {
            text: "Still checking...".to_string(),
            tool_calls: vec![tool_call],
            is_finished: false,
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
            Some(DriftValue::Array(vec![DriftValue::String(Arc::new(
                "get_weather".to_string(),
            ))])),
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
        },
        GenerateResponse {
            text: "LA is 80F and clear.".to_string(),
            tool_calls: vec![],
            is_finished: true,
        },
    ];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let binding = LlmBinding::with_tool_registry(
        Arc::new(Mutex::new(mock)),
        registry,
    );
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
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_registry(
        Arc::new(Mutex::new(mock)),
        Some(registry),
    );

    let result = conv
        .send(
            DriftValue::String(Arc::new("Hello".to_string())),
            Some(DriftValue::Array(vec![])),
        )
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
    }];
    let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
    let conv = Conversation::with_registry(
        Arc::new(Mutex::new(mock)),
        Some(registry),
    );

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
