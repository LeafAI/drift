//! Stateful conversation management for LLM interactions with tool call support.

use std::collections::HashMap;
use std::sync::Arc;

use aisdk::core::messages::{Message, Messages};
use aisdk::core::tools::ToolList;
use drift_provider::{create_aisdk_tool, TextGenerator, ToolCall};
use drift_script::value::{DriftValue, NativeFn};
use drift_tools::ToolRegistry;
use tokio::sync::Mutex;

use crate::llm::{build_messages, tool_calls_to_drift};

/// A single message in a conversation.
#[derive(Debug, Clone)]
pub struct ConversationMessage {
    /// The role of the message sender (e.g., "user", "assistant", "system", "tool").
    pub role: String,
    /// The content of the message.
    pub content: String,
}

impl ConversationMessage {
    /// Creates a new conversation message.
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
        }
    }
}

/// A stateful conversation that maintains message history and handles tool call loops.
#[derive(Clone)]
pub struct Conversation {
    history: Arc<Mutex<Vec<ConversationMessage>>>,
    provider: Arc<Mutex<Box<dyn TextGenerator>>>,
    max_tool_iterations: u32,
    tool_registry: Option<Arc<Mutex<ToolRegistry>>>,
}

impl Conversation {
    /// Creates a new Conversation with the given provider and default max_tool_iterations (10).
    pub fn new(provider: Arc<Mutex<Box<dyn TextGenerator>>>) -> Self {
        Self::with_max_iterations(provider, 10)
    }

    pub fn with_registry(
        provider: Arc<Mutex<Box<dyn TextGenerator>>>,
        tool_registry: Option<Arc<Mutex<ToolRegistry>>>,
    ) -> Self {
        Self::with_max_iterations_and_registry(provider, 10, tool_registry)
    }

    pub fn with_max_iterations(
        provider: Arc<Mutex<Box<dyn TextGenerator>>>,
        max_tool_iterations: u32,
    ) -> Self {
        Self::with_max_iterations_and_registry(provider, max_tool_iterations, None)
    }

    pub fn with_max_iterations_and_registry(
        provider: Arc<Mutex<Box<dyn TextGenerator>>>,
        max_tool_iterations: u32,
        tool_registry: Option<Arc<Mutex<ToolRegistry>>>,
    ) -> Self {
        Self {
            history: Arc::new(Mutex::new(Vec::new())),
            provider,
            max_tool_iterations,
            tool_registry,
        }
    }

    /// Appends a message to the conversation history.
    pub async fn append(&self, role: impl Into<String>, content: impl Into<String>) {
        let mut history = self.history.lock().await;
        history.push(ConversationMessage::new(role, content));
    }

    /// Returns a copy of the current conversation history.
    pub async fn history(&self) -> Vec<ConversationMessage> {
        let history = self.history.lock().await;
        history.clone()
    }

    /// Clears the conversation history.
    pub async fn clear(&self) {
        let mut history = self.history.lock().await;
        history.clear();
    }

    /// Sends messages to the LLM, appending them to history and handling tool call loops.
    /// Returns the final response after all tool calls are resolved or max iterations is reached.
    pub async fn send(
        &self,
        messages: DriftValue,
        tools: Option<DriftValue>,
    ) -> DriftValue {
        let (input_messages, messages_drift) = match messages {
            DriftValue::Array(arr) => {
                let msgs = build_messages(&arr);
                (msgs, DriftValue::Array(arr))
            }
            DriftValue::String(s) => {
                let msgs = vec![Message::User(aisdk::core::UserMessage {
                    content: s.as_ref().clone(),
                })];
                let mut msg_obj = HashMap::new();
                msg_obj.insert(
                    "role".to_string(),
                    DriftValue::String(Arc::new("user".to_string())),
                );
                msg_obj.insert(
                    "content".to_string(),
                    DriftValue::String(Arc::new(s.as_ref().clone())),
                );
                (msgs, DriftValue::Array(vec![DriftValue::Object(msg_obj)]))
            }
            _ => {
                return make_error("send requires messages array or string");
            }
        };

        {
            let mut history = self.history.lock().await;
            if let DriftValue::Array(arr) = &messages_drift {
                for msg in arr {
                    if let DriftValue::Object(obj) = msg {
                        let role = obj.get("role").and_then(|v| match v {
                            DriftValue::String(s) => Some(s.as_ref().clone()),
                            _ => None,
                        });
                        let content = obj.get("content").and_then(|v| match v {
                            DriftValue::String(s) => Some(s.as_ref().clone()),
                            _ => None,
                        });
                        if let (Some(r), Some(c)) = (role, content) {
                            history.push(ConversationMessage::new(r, c));
                        }
                    }
                }
            }
        }

        let tool_list = self.parse_tools(tools).await;
        let mut current_iteration = 0;
        let mut final_response_text = String::new();
        let mut final_tool_calls: Vec<ToolCall> = Vec::new();

        while current_iteration < self.max_tool_iterations {
            let history_messages = self.build_history_messages().await;
            let all_messages: Messages = input_messages
                .iter()
                .cloned()
                .chain(history_messages.iter().cloned())
                .collect();

            let mut provider_lock = self.provider.lock().await;
            let response = match provider_lock
                .generate_text_with_tools(all_messages, tool_list.clone())
                .await
            {
                Ok(r) => r,
                Err(e) => return make_error(&e.to_string()),
            };
            drop(provider_lock);

            final_response_text = response.text.clone();
            final_tool_calls = response.tool_calls.clone();

            {
                let mut history = self.history.lock().await;
                history.push(ConversationMessage::new("assistant", &response.text));
            }

            if response.tool_calls.is_empty() || response.is_finished {
                break;
            }

            for tool_call in &response.tool_calls {
                let tool_result = format!(
                    "Tool {} called with arguments: {}",
                    tool_call.name, tool_call.arguments
                );
                self.append("tool", tool_result).await;
            }

            current_iteration += 1;
        }

        let mut obj = HashMap::new();
        obj.insert(
            "text".to_string(),
            DriftValue::String(Arc::new(final_response_text)),
        );
        obj.insert(
            "finished".to_string(),
            DriftValue::Bool(current_iteration < self.max_tool_iterations),
        );
        obj.insert(
            "tool_calls".to_string(),
            tool_calls_to_drift(&final_tool_calls),
        );
        obj.insert(
            "iterations".to_string(),
            DriftValue::Number(current_iteration as f64),
        );
        DriftValue::Object(obj)
    }

    async fn parse_tools(&self, tools: Option<DriftValue>) -> Option<ToolList> {
        let tool_names: Vec<String> = match tools {
            Some(DriftValue::Array(arr)) => arr
                .iter()
                .filter_map(|v| match v {
                    DriftValue::String(s) => Some(s.as_ref().clone()),
                    _ => None,
                })
                .collect(),
            None => {
                let registry = match &self.tool_registry {
                    Some(r) => r,
                    None => return None,
                };
                let guard = registry.lock().await;
                let names: Vec<String> = guard.list();
                if names.is_empty() {
                    return None;
                }
                names
            }
            _ => return None,
        };

        if tool_names.is_empty() {
            return None;
        }

        let registry = match &self.tool_registry {
            Some(r) => r,
            None => return None,
        };

        let guard = registry.lock().await;
        let mut tools_vec = Vec::new();

        for tool_name in &tool_names {
            if let Some(tool) = guard.get(tool_name) {
                let name = tool.name().to_string();
                let description = tool.description().to_string();
                let input_schema = tool.parameters_schema();

                let tool_name_owned = tool_name.clone();
                let registry_arc = Arc::clone(registry);

                let aisdk_tool = create_aisdk_tool(
                    name,
                    description,
                    input_schema,
                    move |input| {
                        let guard = match registry_arc.try_lock() {
                            Ok(g) => g,
                            Err(_) => return Err("Tool registry lock failed".to_string()),
                        };
                        match guard.get(&tool_name_owned) {
                            Some(t) => t
                                .execute(&input)
                                .map(|v| v.to_string())
                                .map_err(|e| e.to_string()),
                            None => Err(format!("Tool not found: {}", tool_name_owned)),
                        }
                    },
                );
                tools_vec.push(aisdk_tool);
            }
        }

        if tools_vec.is_empty() {
            None
        } else {
            Some(ToolList::new(tools_vec))
        }
    }

    async fn build_history_messages(&self) -> Messages {
        let history = self.history.lock().await;
        let mut messages = Vec::new();
        for msg in history.iter() {
            match msg.role.as_str() {
                "system" => messages.push(Message::System(aisdk::core::SystemMessage {
                    content: msg.content.clone(),
                })),
                "user" => messages.push(Message::User(aisdk::core::UserMessage {
                    content: msg.content.clone(),
                })),
                "assistant" => messages.push(Message::Assistant(
                    aisdk::core::AssistantMessage {
                        content: aisdk::core::language_model::LanguageModelResponseContentType::Text(
                            msg.content.clone(),
                        ),
                        usage: None,
                    },
                )),
                _ => {}
            }
        }
        messages
    }
}

fn make_error(message: &str) -> DriftValue {
    let mut obj = HashMap::new();
    obj.insert("success".to_string(), DriftValue::Bool(false));
    obj.insert(
        "error".to_string(),
        DriftValue::String(Arc::new(message.to_string())),
    );
    DriftValue::Object(obj)
}

/// Creates the `conversation` native function that returns a Conversation object.
pub fn conversation_fn(
    provider: Arc<Mutex<Box<dyn TextGenerator>>>,
    tool_registry: Option<Arc<Mutex<ToolRegistry>>>,
) -> NativeFn {
    Arc::new(move |_args| {
        let provider = Arc::clone(&provider);
        let tool_registry = tool_registry.clone();
        Box::pin(async move {
            let conversation = Arc::new(Conversation::with_registry(provider, tool_registry));

            let conversation_obj = create_conversation_object(conversation);
            DriftValue::Object(conversation_obj)
        })
    })
}

fn create_conversation_object(conversation: Arc<Conversation>) -> HashMap<String, DriftValue> {
    let mut obj = HashMap::new();

    let conv_send = Arc::clone(&conversation);
    let send_fn: NativeFn = Arc::new(move |args| {
        let conv = Arc::clone(&conv_send);
        Box::pin(async move {
            let messages = args.first().cloned().unwrap_or(DriftValue::Array(vec![]));
            let tools = args.get(1).cloned();
            conv.send(messages, tools).await
        })
    });

    let conv_append = Arc::clone(&conversation);
    let append_fn: NativeFn = Arc::new(move |args| {
        let conv = Arc::clone(&conv_append);
        Box::pin(async move {
            let role = match args.first() {
                Some(DriftValue::String(s)) => s.as_ref().clone(),
                _ => {
                    return make_error("append requires role string");
                }
            };
            let content = match args.get(1) {
                Some(DriftValue::String(s)) => s.as_ref().clone(),
                _ => {
                    return make_error("append requires content string");
                }
            };
            conv.append(role, content).await;
            let mut result = HashMap::new();
            result.insert("success".to_string(), DriftValue::Bool(true));
            DriftValue::Object(result)
        })
    });

    let conv_history = Arc::clone(&conversation);
    let history_fn: NativeFn = Arc::new(move |_args| {
        let conv = Arc::clone(&conv_history);
        Box::pin(async move {
            let history = conv.history().await;
            let result: Vec<DriftValue> = history
                .into_iter()
                .map(|msg| {
                    let mut msg_obj = HashMap::new();
                    msg_obj.insert(
                        "role".to_string(),
                        DriftValue::String(Arc::new(msg.role)),
                    );
                    msg_obj.insert(
                        "content".to_string(),
                        DriftValue::String(Arc::new(msg.content)),
                    );
                    DriftValue::Object(msg_obj)
                })
                .collect();
            DriftValue::Array(result)
        })
    });

    let conv_clear = Arc::clone(&conversation);
    let clear_fn: NativeFn = Arc::new(move |_args| {
        let conv = Arc::clone(&conv_clear);
        Box::pin(async move {
            conv.clear().await;
            let mut result = HashMap::new();
            result.insert("success".to_string(), DriftValue::Bool(true));
            DriftValue::Object(result)
        })
    });

    obj.insert("send".to_string(), DriftValue::NativeFunction(send_fn));
    obj.insert(
        "append".to_string(),
        DriftValue::NativeFunction(append_fn),
    );
    obj.insert(
        "history".to_string(),
        DriftValue::NativeFunction(history_fn),
    );
    obj.insert(
        "clear".to_string(),
        DriftValue::NativeFunction(clear_fn),
    );

    obj
}
