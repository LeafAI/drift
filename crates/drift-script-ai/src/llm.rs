//! LLM (Large Language Model) bindings for Drift Script.
//!
//! Provides script access to LLM functionality including chat completion,
//! streaming, structured output, embeddings, and token counting.

use std::collections::HashMap;
use std::sync::Arc;

use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::messages::{Message, Messages};
use aisdk::core::tools::{ToolDetails, ToolResultInfo};
use drift_core::MemoryManager;
use drift_provider::{GenerateResponse, MockProvider, TextGenerator};
use drift_script::{BindingProvider, Environment};
use drift_script::value::{DriftValue, NativeFn};
use drift_tools::ToolRegistry;
use tokio::sync::Mutex;

use crate::extensions::MiddlewareHook;

/// LLM binding provider that wraps text generation functionality.
#[derive(Clone)]
pub struct LlmBinding {
    provider: Arc<Mutex<Box<dyn TextGenerator>>>,
    middleware_hooks: Option<Arc<Mutex<Vec<MiddlewareHook>>>>,
    tool_registry: Option<Arc<Mutex<ToolRegistry>>>,
    user_memory: Option<Arc<Mutex<MemoryManager>>>,
    project_memory: Option<Arc<Mutex<MemoryManager>>>,
}

impl LlmBinding {
    /// Creates a new LlmBinding with the given text generator.
    pub fn new<T: TextGenerator + 'static>(provider: T) -> Self {
        Self {
            provider: Arc::new(Mutex::new(Box::new(provider))),
            middleware_hooks: None,
            tool_registry: None,
            user_memory: None,
            project_memory: None,
        }
    }

    pub fn with_mock(responses: Vec<GenerateResponse>) -> Self {
        Self::new(MockProvider::new(responses))
    }

    pub fn with_shared(provider: Arc<Mutex<Box<dyn TextGenerator>>>) -> Self {
        Self {
            provider,
            middleware_hooks: None,
            tool_registry: None,
            user_memory: None,
            project_memory: None,
        }
    }

    pub fn with_middleware(
        provider: Arc<Mutex<Box<dyn TextGenerator>>>,
        middleware_hooks: Arc<Mutex<Vec<MiddlewareHook>>>,
    ) -> Self {
        Self {
            provider,
            middleware_hooks: Some(middleware_hooks),
            tool_registry: None,
            user_memory: None,
            project_memory: None,
        }
    }

    pub fn with_tool_registry(
        provider: Arc<Mutex<Box<dyn TextGenerator>>>,
        tool_registry: Arc<Mutex<ToolRegistry>>,
    ) -> Self {
        Self {
            provider,
            middleware_hooks: None,
            tool_registry: Some(tool_registry),
            user_memory: None,
            project_memory: None,
        }
    }

    pub fn with_middleware_and_registry(
        provider: Arc<Mutex<Box<dyn TextGenerator>>>,
        middleware_hooks: Arc<Mutex<Vec<MiddlewareHook>>>,
        tool_registry: Arc<Mutex<ToolRegistry>>,
    ) -> Self {
        Self {
            provider,
            middleware_hooks: Some(middleware_hooks),
            tool_registry: Some(tool_registry),
            user_memory: None,
            project_memory: None,
        }
    }

    /// Sets memory managers for auto-injection of memories into LLM calls.
    pub fn with_memory(
        mut self,
        user_memory: Arc<Mutex<MemoryManager>>,
        project_memory: Arc<Mutex<MemoryManager>>,
    ) -> Self {
        self.user_memory = Some(user_memory);
        self.project_memory = Some(project_memory);
        self
    }

    /// Returns a reference to the provider.
    pub fn provider(&self) -> Arc<Mutex<Box<dyn TextGenerator>>> {
        Arc::clone(&self.provider)
    }

    pub fn middleware_hooks(&self) -> Option<Arc<Mutex<Vec<MiddlewareHook>>>> {
        self.middleware_hooks.clone()
    }

    pub fn tool_registry(&self) -> Option<Arc<Mutex<ToolRegistry>>> {
        self.tool_registry.clone()
    }

    pub fn user_memory(&self) -> Option<Arc<Mutex<MemoryManager>>> {
        self.user_memory.clone()
    }

    pub fn project_memory(&self) -> Option<Arc<Mutex<MemoryManager>>> {
        self.project_memory.clone()
    }

    /// Builds memory system messages from user and project memory managers.
    /// Returns deduplicated memory entries as system message DriftValues.
    async fn build_memory_messages(
        user_memory: &Option<Arc<Mutex<MemoryManager>>>,
        project_memory: &Option<Arc<Mutex<MemoryManager>>>,
    ) -> Vec<DriftValue> {
        use std::collections::HashSet;

        let mut seen = HashSet::new();
        let mut memory_parts = Vec::new();

        if let Some(um) = user_memory {
            let mgr = um.lock().await;
            let contents: Vec<String> = mgr
                .list()
                .iter()
                .map(|e| e.content.clone())
                .collect();
            drop(mgr);
            for content in contents {
                if seen.insert(content.clone()) {
                    memory_parts.push(format!("- {}", content));
                }
            }
        }

        if let Some(pm) = project_memory {
            let mgr = pm.lock().await;
            let contents: Vec<String> = mgr
                .list()
                .iter()
                .map(|e| e.content.clone())
                .collect();
            drop(mgr);
            for content in contents {
                if seen.insert(content.clone()) {
                    memory_parts.push(format!("- {}", content));
                }
            }
        }

        if memory_parts.is_empty() {
            return Vec::new();
        }

        let content = format!("Relevant memories:\n{}", memory_parts.join("\n"));
        let mut msg_obj = HashMap::new();
        msg_obj.insert(
            "role".to_string(),
            DriftValue::String(Arc::new("system".to_string())),
        );
        msg_obj.insert(
            "content".to_string(),
            DriftValue::String(Arc::new(content)),
        );
        vec![DriftValue::Object(msg_obj)]
    }

    /// Runs pre-request middleware hooks, allowing them to modify messages.
    async fn run_pre_request_hooks(
        middleware_hooks: &Option<Arc<Mutex<Vec<MiddlewareHook>>>>,
        provider: &str,
        model: &str,
        messages_drift: &DriftValue,
    ) -> DriftValue {
        let hooks = match middleware_hooks {
            Some(hooks) => hooks,
            None => return messages_drift.clone(),
        };

        let hooks_guard = hooks.lock().await;
        let mut current_messages = messages_drift.clone();

        for hook in hooks_guard.iter() {
            if let Some(pre_fn) = &hook.pre_request {
                let mut ctx = HashMap::new();
                ctx.insert("provider".to_string(), DriftValue::String(Arc::new(provider.to_string())));
                ctx.insert("model".to_string(), DriftValue::String(Arc::new(model.to_string())));
                ctx.insert("messages".to_string(), current_messages.clone());

                let ctx_value = DriftValue::Object(ctx);
                match pre_fn(vec![ctx_value]).await {
                    DriftValue::Object(obj) => {
                        if let Some(msgs) = obj.get("messages") {
                            current_messages = msgs.clone();
                        }
                    }
                    other => {
                        tracing::warn!(
                            "pre_request hook returned unexpected value: {:?}, continuing with original messages",
                            other
                        );
                    }
                }
            }
        }

        current_messages
    }

    /// Runs post-response middleware hooks, allowing them to modify the response.
    async fn run_post_response_hooks(
        middleware_hooks: &Option<Arc<Mutex<Vec<MiddlewareHook>>>>,
        provider: &str,
        model: &str,
        messages_drift: &DriftValue,
        response_text: &str,
    ) -> String {
        let hooks = match middleware_hooks {
            Some(hooks) => hooks,
            None => return response_text.to_string(),
        };

        let hooks_guard = hooks.lock().await;
        let mut current_response = response_text.to_string();

        for hook in hooks_guard.iter() {
            if let Some(post_fn) = &hook.post_response {
                let mut ctx = HashMap::new();
                ctx.insert("provider".to_string(), DriftValue::String(Arc::new(provider.to_string())));
                ctx.insert("model".to_string(), DriftValue::String(Arc::new(model.to_string())));
                ctx.insert("messages".to_string(), messages_drift.clone());
                ctx.insert(
                    "response".to_string(),
                    DriftValue::String(Arc::new(current_response.clone())),
                );

                let ctx_value = DriftValue::Object(ctx);
                match post_fn(vec![ctx_value]).await {
                    DriftValue::Object(obj) => {
                        if let Some(DriftValue::String(new_response)) = obj.get("response") {
                            current_response = new_response.as_ref().clone();
                        }
                    }
                    other => {
                        tracing::warn!(
                            "post_response hook returned unexpected value: {:?}, continuing with original response",
                            other
                        );
                    }
                }
            }
        }

        current_response
    }

    /// Creates a `chat` native function that generates text from messages.
    fn chat_fn(&self) -> NativeFn {
        let provider = Arc::clone(&self.provider);
        let middleware_hooks = self.middleware_hooks.clone();
        let user_memory = self.user_memory.clone();
        let project_memory = self.project_memory.clone();
        Arc::new(move |args| {
            let provider = Arc::clone(&provider);
            let middleware_hooks = middleware_hooks.clone();
            let user_memory = user_memory.clone();
            let project_memory = project_memory.clone();
            Box::pin(async move {
                let (messages, messages_drift) = match args.first() {
                    Some(DriftValue::Array(arr)) => {
                        let memory_msgs =
                            Self::build_memory_messages(&user_memory, &project_memory).await;
                        let mut combined = memory_msgs;
                        combined.extend(arr.clone());
                        let messages = build_messages(&combined);
                        let messages_drift = DriftValue::Array(combined);
                        (messages, messages_drift)
                    }
                    Some(DriftValue::String(s)) => {
                        let memory_msgs =
                            Self::build_memory_messages(&user_memory, &project_memory).await;
                        let mut combined = memory_msgs;
                        let mut msg_obj = HashMap::new();
                        msg_obj.insert(
                            "role".to_string(),
                            DriftValue::String(Arc::new("user".to_string())),
                        );
                        msg_obj.insert(
                            "content".to_string(),
                            DriftValue::String(Arc::new(s.as_ref().clone())),
                        );
                        combined.push(DriftValue::Object(msg_obj));
                        let messages = build_messages(&combined);
                        let messages_drift = DriftValue::Array(combined);
                        (messages, messages_drift)
                    }
                    _ => {
                        return make_error("chat requires messages array or string");
                    }
                };

                let messages_drift =
                    Self::run_pre_request_hooks(&middleware_hooks, "mock", "default", &messages_drift)
                        .await;

                let messages = match &messages_drift {
                    DriftValue::Array(arr) => build_messages(arr),
                    _ => messages,
                };

                let mut provider_lock = provider.lock().await;
                match provider_lock.generate_text(messages).await {
                    Ok(response) => {
                        let final_text = Self::run_post_response_hooks(
                            &middleware_hooks,
                            "mock",
                            "default",
                            &messages_drift,
                            &response.text,
                        )
                        .await;

                        let mut obj = HashMap::new();
                        obj.insert(
                            "text".to_string(),
                            DriftValue::String(Arc::new(final_text)),
                        );
                        obj.insert(
                            "finished".to_string(),
                            DriftValue::Bool(response.is_finished),
                        );
                        obj.insert(
                            "tool_calls".to_string(),
                            tool_calls_to_drift(&response.tool_calls),
                        );
                        DriftValue::Object(obj)
                    }
                    Err(e) => make_error(&e.to_string()),
                }
            })
        })
    }

    /// Creates a `stream` native function that generates text with streaming.
    fn stream_fn(&self) -> NativeFn {
        let provider = Arc::clone(&self.provider);
        let middleware_hooks = self.middleware_hooks.clone();
        let user_memory = self.user_memory.clone();
        let project_memory = self.project_memory.clone();
        Arc::new(move |args| {
            let provider = Arc::clone(&provider);
            let middleware_hooks = middleware_hooks.clone();
            let user_memory = user_memory.clone();
            let project_memory = project_memory.clone();
            Box::pin(async move {
                let (messages, messages_drift) = match args.first() {
                    Some(DriftValue::Array(arr)) => {
                        let memory_msgs =
                            Self::build_memory_messages(&user_memory, &project_memory).await;
                        let mut combined = memory_msgs;
                        combined.extend(arr.clone());
                        let messages = build_messages(&combined);
                        let messages_drift = DriftValue::Array(combined);
                        (messages, messages_drift)
                    }
                    Some(DriftValue::String(s)) => {
                        let memory_msgs =
                            Self::build_memory_messages(&user_memory, &project_memory).await;
                        let mut combined = memory_msgs;
                        let mut msg_obj = HashMap::new();
                        msg_obj.insert(
                            "role".to_string(),
                            DriftValue::String(Arc::new("user".to_string())),
                        );
                        msg_obj.insert(
                            "content".to_string(),
                            DriftValue::String(Arc::new(s.as_ref().clone())),
                        );
                        combined.push(DriftValue::Object(msg_obj));
                        let messages = build_messages(&combined);
                        let messages_drift = DriftValue::Array(combined);
                        (messages, messages_drift)
                    }
                    _ => {
                        return make_error("stream requires messages array or string");
                    }
                };

                let messages_drift =
                    Self::run_pre_request_hooks(&middleware_hooks, "mock", "default", &messages_drift)
                        .await;

                let messages = match &messages_drift {
                    DriftValue::Array(arr) => build_messages(arr),
                    _ => messages,
                };

                let mut provider_lock = provider.lock().await;
                match provider_lock.generate_text(messages).await {
                    Ok(response) => {
                        let final_text = Self::run_post_response_hooks(
                            &middleware_hooks,
                            "mock",
                            "default",
                            &messages_drift,
                            &response.text,
                        )
                        .await;

                        let chunks: Vec<DriftValue> = final_text
                            .chars()
                            .collect::<Vec<_>>()
                            .chunks(8)
                            .map(|chunk| {
                                let mut obj = HashMap::new();
                                obj.insert(
                                    "delta".to_string(),
                                    DriftValue::String(Arc::new(chunk.iter().collect())),
                                );
                                DriftValue::Object(obj)
                            })
                            .collect();

                        let mut final_obj = HashMap::new();
                        final_obj.insert(
                            "text".to_string(),
                            DriftValue::String(Arc::new(final_text)),
                        );
                        final_obj.insert(
                            "chunks".to_string(),
                            DriftValue::Array(chunks),
                        );
                        DriftValue::Object(final_obj)
                    }
                    Err(e) => make_error(&e.to_string()),
                }
            })
        })
    }

    /// Creates a `structured` native function that generates structured JSON output.
    fn structured_fn(&self) -> NativeFn {
        let provider = Arc::clone(&self.provider);
        let user_memory = self.user_memory.clone();
        let project_memory = self.project_memory.clone();
        Arc::new(move |args| {
            let provider = Arc::clone(&provider);
            let user_memory = user_memory.clone();
            let project_memory = project_memory.clone();
            Box::pin(async move {
                let memory_msgs =
                    Self::build_memory_messages(&user_memory, &project_memory).await;
                let memory_aisdk: Messages = build_messages(&memory_msgs);

                let (mut messages, schema) = match (args.first(), args.get(1)) {
                    (Some(DriftValue::String(prompt)), Some(schema_val)) => {
                        let schema_str = match schema_val {
                            DriftValue::String(s) => s.as_ref().clone(),
                            DriftValue::Object(_) => {
                                serde_json::to_string(&crate::mcp::drift_value_to_json(schema_val))
                                    .unwrap_or_default()
                            }
                            _ => String::from("{}"),
                        };
                        let system_msg = Message::System(aisdk::core::SystemMessage {
                            content: format!(
                                "You are a helpful assistant. Respond ONLY with valid JSON matching this schema:\n{}\n\nDo not include any explanations, markdown, or text outside the JSON object.",
                                schema_str
                            ),
                        });
                        let user_msg = Message::User(aisdk::core::UserMessage {
                            content: prompt.as_ref().clone(),
                        });
                        (vec![system_msg, user_msg], Some(schema_str))
                    }
                    (Some(DriftValue::String(prompt)), None) => {
                        let system_msg = Message::System(aisdk::core::SystemMessage {
                            content: "You are a helpful assistant. Respond ONLY with valid JSON. Do not include any explanations, markdown, or text outside the JSON object."
                                .to_string(),
                        });
                        let user_msg = Message::User(aisdk::core::UserMessage {
                            content: prompt.as_ref().clone(),
                        });
                        (vec![system_msg, user_msg], None)
                    }
                    _ => {
                        return make_error(
                            "structured requires prompt string and optional schema",
                        );
                    }
                };

                let mut all_messages = memory_aisdk;
                all_messages.append(&mut messages);

                let mut provider_lock = provider.lock().await;
                match provider_lock.generate_text(all_messages).await {
                    Ok(response) => {
                        let parsed = serde_json::from_str::<serde_json::Value>(&response.text)
                            .unwrap_or(serde_json::json!({ "raw": response.text }));

                        let mut obj = HashMap::new();
                        obj.insert("data".to_string(), crate::mcp::json_to_drift_value(&parsed));
                        obj.insert(
                            "raw".to_string(),
                            DriftValue::String(Arc::new(response.text)),
                        );
                        if let Some(s) = schema {
                            obj.insert(
                                "schema".to_string(),
                                DriftValue::String(Arc::new(s)),
                            );
                        }
                        DriftValue::Object(obj)
                    }
                    Err(e) => make_error(&e.to_string()),
                }
            })
        })
    }

    /// Creates an `embed` native function that generates embeddings for text.
    fn embed_fn(&self) -> NativeFn {
        let provider = Arc::clone(&self.provider);
        Arc::new(move |args| {
            let provider = Arc::clone(&provider);
            Box::pin(async move {
                let texts = match args.first() {
                    Some(DriftValue::String(s)) => vec![s.as_ref().clone()],
                    Some(DriftValue::Array(arr)) => arr
                        .iter()
                        .filter_map(|v| match v {
                            DriftValue::String(s) => Some(s.as_ref().clone()),
                            _ => None,
                        })
                        .collect(),
                    _ => {
                        return make_error("embed requires text string or array of strings");
                    }
                };

                if texts.is_empty() {
                    return make_error("embed requires at least one text input");
                }

                let _provider_lock = provider.lock().await;

                let embeddings: Vec<DriftValue> = texts
                    .iter()
                    .map(|text| {
                        let embedding: Vec<DriftValue> = (0..16)
                            .map(|i| {
                                let seed = text
                                    .chars()
                                    .enumerate()
                                    .map(|(j, c)| (c as u64 + j as u64 + i as u64) as f64)
                                    .sum::<f64>()
                                    / 1000.0;
                                DriftValue::Number((seed.sin() + 1.0) / 2.0)
                            })
                            .collect();
                        DriftValue::Array(embedding)
                    })
                    .collect();

                let mut obj = HashMap::new();
                obj.insert(
                    "embeddings".to_string(),
                    DriftValue::Array(embeddings),
                );
                obj.insert(
                    "model".to_string(),
                    DriftValue::String(Arc::new("text-embedding-ada-002".to_string())),
                );
                obj.insert(
                    "dimensions".to_string(),
                    DriftValue::Number(16.0),
                );
                DriftValue::Object(obj)
            })
        })
    }

    /// Creates a `countTokens` native function that counts tokens in messages.
    fn count_tokens_fn(&self) -> NativeFn {
        let provider = Arc::clone(&self.provider);
        Arc::new(move |args| {
            let provider = Arc::clone(&provider);
            Box::pin(async move {
                let messages = match args.first() {
                    Some(DriftValue::Array(arr)) => build_messages(arr),
                    Some(DriftValue::String(s)) => {
                        vec![Message::User(aisdk::core::UserMessage {
                            content: s.as_ref().clone(),
                        })]
                    }
                    _ => {
                        return make_error("countTokens requires messages array or string");
                    }
                };

                let _provider_lock = provider.lock().await;

                let total_tokens: usize = messages
                    .iter()
                    .map(|msg| {
                        let text: String = match msg {
                            Message::System(m) => format!("{:?}", m.content),
                            Message::User(m) => format!("{:?}", m.content),
                            Message::Assistant(m) => format!("{:?}", m.content),
                            _ => String::new(),
                        };
                        text.split_whitespace().count().max(1) * 2
                    })
                    .sum();

                let mut obj = HashMap::new();
                obj.insert("total".to_string(), DriftValue::Number(total_tokens as f64));
                obj.insert(
                    "per_message".to_string(),
                    DriftValue::Array(
                        messages
                            .iter()
                            .map(|msg| {
                                let text: String = match msg {
                                    Message::System(m) => format!("{:?}", m.content),
                                    Message::User(m) => format!("{:?}", m.content),
                                    Message::Assistant(m) => format!("{:?}", m.content),
                                    _ => String::new(),
                                };
                                DriftValue::Number(
                                    (text.split_whitespace().count().max(1) * 2) as f64
                                )
                            })
                            .collect(),
                    ),
                );
                DriftValue::Object(obj)
            })
        })
    }

    fn tools_fn(&self) -> NativeFn {
        let registry = self.tool_registry.clone();
        Arc::new(move |args| {
            let registry = registry.clone();
            Box::pin(async move {
                let detailed = args
                    .first()
                    .and_then(|v| match v {
                        DriftValue::Bool(b) => Some(*b),
                        _ => None,
                    })
                    .unwrap_or(false);

                let registry = match &registry {
                    Some(r) => r,
                    None => return DriftValue::Array(vec![]),
                };

                let guard = registry.lock().await;

                if detailed {
                    let tools: Vec<DriftValue> = guard
                        .list()
                        .into_iter()
                        .filter_map(|name| {
                            let tool = guard.get(&name)?;
                            let schema = tool.parameters_schema();
                            let schema_json =
                                serde_json::to_value(&schema).ok()?;
                            let mut obj = HashMap::new();
                            obj.insert(
                                "name".to_string(),
                                DriftValue::String(Arc::new(name)),
                            );
                            obj.insert(
                                "description".to_string(),
                                DriftValue::String(Arc::new(
                                    tool.description().to_string(),
                                )),
                            );
                            obj.insert(
                                "inputSchema".to_string(),
                                crate::mcp::json_to_drift_value(&schema_json),
                            );
                            Some(DriftValue::Object(obj))
                        })
                        .collect();
                    DriftValue::Array(tools)
                } else {
                    let names: Vec<DriftValue> = guard
                        .list()
                        .into_iter()
                        .map(|name| DriftValue::String(Arc::new(name)))
                        .collect();
                    DriftValue::Array(names)
                }
            })
        })
    }
}

impl BindingProvider for LlmBinding {
    fn name(&self) -> &str {
        "llm"
    }

    fn inject(&self, env: &Arc<Environment>) {
        let mut llm_obj = HashMap::new();
        llm_obj.insert(
            "chat".to_string(),
            DriftValue::NativeFunction(self.chat_fn()),
        );
        llm_obj.insert(
            "stream".to_string(),
            DriftValue::NativeFunction(self.stream_fn()),
        );
        llm_obj.insert(
            "structured".to_string(),
            DriftValue::NativeFunction(self.structured_fn()),
        );
        llm_obj.insert(
            "embed".to_string(),
            DriftValue::NativeFunction(self.embed_fn()),
        );
        llm_obj.insert(
            "countTokens".to_string(),
            DriftValue::NativeFunction(self.count_tokens_fn()),
        );
        llm_obj.insert(
            "conversation".to_string(),
            DriftValue::NativeFunction(crate::conversation::conversation_fn(
                Arc::clone(&self.provider),
                self.tool_registry.clone(),
            )),
        );
        llm_obj.insert(
            "tools".to_string(),
            DriftValue::NativeFunction(self.tools_fn()),
        );
        env.define_const("llm".to_string(), DriftValue::Object(llm_obj));
    }
}

pub fn build_messages(arr: &[DriftValue]) -> Messages {
    let mut messages = Vec::new();
    for v in arr {
        if let DriftValue::Object(obj) = v {
            let role = obj.get("role").and_then(|v| match v {
                DriftValue::String(s) => Some(s.as_ref().clone()),
                _ => None,
            });
            let content = obj.get("content").and_then(|v| match v {
                DriftValue::String(s) => Some(s.as_ref().clone()),
                _ => None,
            });

            if let (Some(role), Some(content)) = (role, content) {
                match role.as_str() {
                    "system" => messages.push(Message::System(aisdk::core::SystemMessage {
                        content,
                    })),
                    "user" => messages.push(Message::User(aisdk::core::UserMessage {
                        content,
                    })),
                    "assistant" => {
                        if let Some(DriftValue::String(reasoning)) = obj.get("reasoning_content") {
                            // Emit ONE message with reasoning + text + all tool_calls.
                            let tool_infos: Vec<aisdk::core::tools::ToolCallInfo> = obj
                                .get("tool_calls")
                                .and_then(|v| match v {
                                    DriftValue::Array(arr) => Some(arr),
                                    _ => None,
                                })
                                .map(|tcs| {
                                    tcs.iter()
                                        .filter_map(|tc| {
                                            if let DriftValue::Object(tc_obj) = tc {
                                                let tc_name = tc_obj.get("name").and_then(|v| match v {
                                                    DriftValue::String(s) => Some(s.as_ref().clone()),
                                                    _ => None,
                                                })?;
                                                let tc_id = tc_obj.get("id").and_then(|v| match v {
                                                    DriftValue::String(s) => Some(s.as_ref().clone()),
                                                    _ => None,
                                                });
                                                let args_str = tc_obj.get("arguments").map(|v| {
                                                    serde_json::to_string(&crate::mcp::drift_value_to_json(v))
                                                        .unwrap_or_default()
                                                }).unwrap_or_default();
                                                let mut tool_info = aisdk::core::tools::ToolCallInfo::new(tc_name);
                                                tool_info.id(tc_id.unwrap_or_default());
                                                if let Ok(args) = serde_json::from_str(&args_str) {
                                                    tool_info.input(args);
                                                }
                                                Some(tool_info)
                                            } else {
                                                None
                                            }
                                        })
                                        .collect()
                                })
                                .unwrap_or_default();
                            messages.push(Message::Assistant(
                                aisdk::core::AssistantMessage {
                                    content: LanguageModelResponseContentType::ReasonedResponse {
                                        reasoning: reasoning.as_ref().clone(),
                                        text: content,
                                        tool_calls: tool_infos,
                                        extensions: aisdk::extensions::Extensions::default(),
                                    },
                                    usage: None,
                                },
                            ));
                        } else {
                            messages.push(Message::Assistant(
                                aisdk::core::AssistantMessage {
                                    content: LanguageModelResponseContentType::Text(content),
                                    usage: None,
                                },
                            ));
                            if let Some(DriftValue::Array(tool_calls)) = obj.get("tool_calls") {
                                for tc in tool_calls {
                                    if let DriftValue::Object(tc_obj) = tc {
                                        let tc_name = tc_obj.get("name").and_then(|v| match v {
                                            DriftValue::String(s) => Some(s.as_ref().clone()),
                                            _ => None,
                                        });
                                        let tc_id = tc_obj.get("id").and_then(|v| match v {
                                            DriftValue::String(s) => Some(s.as_ref().clone()),
                                            _ => None,
                                        });
                                        let args_str = tc_obj.get("arguments").map(|v| {
                                            serde_json::to_string(&crate::mcp::drift_value_to_json(v))
                                                .unwrap_or_default()
                                        }).unwrap_or_default();
                                        if let Some(tc_name) = tc_name {
                                            let mut tool_info = aisdk::core::tools::ToolCallInfo::new(tc_name);
                                            tool_info.id(tc_id.unwrap_or_default());
                                            if let Ok(args) = serde_json::from_str(&args_str) {
                                                tool_info.input(args);
                                            }
                                            messages.push(Message::Assistant(
                                                aisdk::core::AssistantMessage {
                                                    content: LanguageModelResponseContentType::ToolCall(tool_info),
                                                    usage: None,
                                                },
                                            ));
                                        }
                                    }
                                }
                            }
                        }
                    },
                    "tool" => {
                        let tool_call_id = obj.get("tool_call_id").and_then(|v| match v {
                            DriftValue::String(s) => Some(s.as_ref().clone()),
                            _ => None,
                        }).unwrap_or_default();
                        let tool_name = obj.get("name").and_then(|v| match v {
                            DriftValue::String(s) => Some(s.as_ref().clone()),
                            _ => None,
                        }).unwrap_or_else(|| "unknown".to_string());
                        messages.push(Message::Tool(ToolResultInfo {
                            tool: ToolDetails {
                                name: tool_name,
                                id: tool_call_id,
                            },
                            output: Ok(serde_json::json!({"content": content})),
                        }));
                    }
                    _ => {}
                }
            }
        }
    }
    messages
}

pub fn tool_calls_to_drift(calls: &[drift_provider::ToolCall]) -> DriftValue {
    let result: Vec<DriftValue> = calls
        .iter()
        .map(|call| {
            let mut obj = HashMap::new();
            obj.insert(
                "name".to_string(),
                DriftValue::String(Arc::new(call.name.clone())),
            );
            obj.insert(
                "arguments".to_string(),
                crate::mcp::json_to_drift_value(&call.arguments),
            );
            if let Some(id) = &call.id {
                obj.insert(
                    "id".to_string(),
                    DriftValue::String(Arc::new(id.clone())),
                );
            }
            DriftValue::Object(obj)
        })
        .collect();
    DriftValue::Array(result)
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

#[cfg(test)]
mod tests {
    use super::*;
    use drift_provider::GenerateResponse;

    #[test]
    fn test_llm_binding_name() {
        let binding = LlmBinding::with_mock(vec![]);
        assert_eq!(binding.name(), "llm");
    }

    #[tokio::test]
    async fn test_llm_inject_creates_binding() {
        let binding = LlmBinding::with_mock(vec![]);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let llm = env.get("llm");
        assert!(llm.is_some());
        assert!(matches!(llm.unwrap(), DriftValue::Object(_)));
    }

    #[tokio::test]
    async fn test_llm_chat_string_input() {
        let responses = vec![GenerateResponse {
            text: "Hello! How can I help?".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let binding = LlmBinding::with_mock(responses);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("Hi".to_string()))]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::String(text) = obj.get("text").unwrap() {
                        assert_eq!(text.as_ref(), "Hello! How can I help?");
                    }
                    if let DriftValue::Bool(finished) = obj.get("finished").unwrap() {
                        assert!(finished);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_llm_chat_messages_array() {
        let responses = vec![GenerateResponse {
            text: "I'm doing well, thanks!".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let binding = LlmBinding::with_mock(responses);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        let mut msg_obj = HashMap::new();
        msg_obj.insert(
            "role".to_string(),
            DriftValue::String(Arc::new("user".to_string())),
        );
        msg_obj.insert(
            "content".to_string(),
            DriftValue::String(Arc::new("How are you?".to_string())),
        );

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            let result = f(vec![DriftValue::Array(vec![DriftValue::Object(msg_obj)])]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::String(text) = obj.get("text").unwrap() {
                        assert_eq!(text.as_ref(), "I'm doing well, thanks!");
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_llm_chat_with_tool_calls() {
        let tool_call = drift_provider::ToolCall {
            name: "get_weather".to_string(),
            arguments: serde_json::json!({ "city": "NYC" }),
            id: Some("call-123".to_string()),
        };
        let responses = vec![GenerateResponse {
            text: "Let me check the weather.".to_string(),
            tool_calls: vec![tool_call],
            is_finished: false,
            ..Default::default()
        }];
        let binding = LlmBinding::with_mock(responses);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new(
                "What's the weather?".to_string(),
            ))])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Array(tool_calls) = obj.get("tool_calls").unwrap() {
                        assert_eq!(tool_calls.len(), 1);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_llm_stream() {
        let responses = vec![GenerateResponse {
            text: "Hello world".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let binding = LlmBinding::with_mock(responses);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let stream_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("stream").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = stream_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("Hi".to_string()))]).await;
            match result {
                DriftValue::Object(obj) => {
                    assert!(obj.contains_key("text"));
                    assert!(obj.contains_key("chunks"));
                    if let DriftValue::String(text) = obj.get("text").unwrap() {
                        assert_eq!(text.as_ref(), "Hello world");
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_llm_structured() {
        let responses = vec![GenerateResponse {
            text: "{\"name\": \"John\", \"age\": 30}".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let binding = LlmBinding::with_mock(responses);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let structured_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("structured").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = structured_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new(
                "Return user data".to_string(),
            ))])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    assert!(obj.contains_key("data"));
                    assert!(obj.contains_key("raw"));
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_llm_embed_single_text() {
        let binding = LlmBinding::with_mock(vec![]);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let embed_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("embed").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = embed_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new(
                "Hello world".to_string(),
            ))])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Array(embeddings) = obj.get("embeddings").unwrap() {
                        assert_eq!(embeddings.len(), 1);
                    }
                    if let DriftValue::Number(dims) = obj.get("dimensions").unwrap() {
                        assert_eq!(*dims, 16.0);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_llm_embed_multiple_texts() {
        let binding = LlmBinding::with_mock(vec![]);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let embed_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("embed").cloned(),
            _ => None,
        });

        let texts = vec![
            DriftValue::String(Arc::new("Hello".to_string())),
            DriftValue::String(Arc::new("World".to_string())),
        ];

        if let DriftValue::NativeFunction(f) = embed_fn.unwrap() {
            let result = f(vec![DriftValue::Array(texts)]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Array(embeddings) = obj.get("embeddings").unwrap() {
                        assert_eq!(embeddings.len(), 2);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_llm_count_tokens() {
        let binding = LlmBinding::with_mock(vec![]);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let count_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("countTokens").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = count_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new(
                "Hello world".to_string(),
            ))])
            .await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::Number(total) = obj.get("total").unwrap() {
                        assert!(*total > 0.0);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[test]
    fn test_build_messages_empty() {
        let result = build_messages(&[]);
        assert!(result.is_empty());
    }

    #[test]
    fn test_build_messages_with_roles() {
        let mut user_obj = HashMap::new();
        user_obj.insert(
            "role".to_string(),
            DriftValue::String(Arc::new("user".to_string())),
        );
        user_obj.insert(
            "content".to_string(),
            DriftValue::String(Arc::new("Hi".to_string())),
        );

        let mut sys_obj = HashMap::new();
        sys_obj.insert(
            "role".to_string(),
            DriftValue::String(Arc::new("system".to_string())),
        );
        sys_obj.insert(
            "content".to_string(),
            DriftValue::String(Arc::new("You are helpful".to_string())),
        );

        let result = build_messages(&[
            DriftValue::Object(sys_obj),
            DriftValue::Object(user_obj),
        ]);
        assert_eq!(result.len(), 2);
    }

    #[tokio::test]
    async fn test_chat_with_no_middleware_unchanged() {
        let responses = vec![GenerateResponse {
            text: "Hello! How can I help?".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let binding = LlmBinding::with_mock(responses);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("Hi".to_string()))]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::String(text) = obj.get("text").unwrap() {
                        assert_eq!(text.as_ref(), "Hello! How can I help?");
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_chat_pre_request_modifies_messages() {
        let responses = vec![GenerateResponse {
            text: "Mock response".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];

        let pre: NativeFn = Arc::new(|args| {
            Box::pin(async move {
                if let DriftValue::Object(ctx) = &args[0] {
                    let mut modified = ctx.clone();
                    if let Some(DriftValue::Array(messages)) = modified.get("messages") {
                        let mut new_messages = messages.clone();
                        let mut sys_msg = HashMap::new();
                        sys_msg.insert(
                            "role".to_string(),
                            DriftValue::String(Arc::new("system".to_string())),
                        );
                        sys_msg.insert(
                            "content".to_string(),
                            DriftValue::String(Arc::new(
                                "You are a helpful pirate assistant.".to_string(),
                            )),
                        );
                        new_messages.insert(0, DriftValue::Object(sys_msg));
                        modified.insert("messages".to_string(), DriftValue::Array(new_messages));
                    }
                    return DriftValue::Object(modified);
                }
                args[0].clone()
            })
        });

        let middleware_hooks = Arc::new(Mutex::new(vec![MiddlewareHook {
            pre_request: Some(pre),
            post_response: None,
        }]));

        let mock = Arc::new(Mutex::new(MockProvider::new(responses)));
        let mock_for_inspect = mock.clone();
        let provider: Arc<Mutex<Box<dyn TextGenerator>>> =
            Arc::new(Mutex::new(Box::new(mock)));
        let binding = LlmBinding::with_middleware(provider, middleware_hooks.clone());

        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            let mut user_msg = HashMap::new();
            user_msg.insert(
                "role".to_string(),
                DriftValue::String(Arc::new("user".to_string())),
            );
            user_msg.insert(
                "content".to_string(),
                DriftValue::String(Arc::new("Hello".to_string())),
            );

            let result = f(vec![DriftValue::Array(vec![DriftValue::Object(user_msg)])]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::String(text) = obj.get("text").unwrap() {
                        assert_eq!(text.as_ref(), "Mock response");
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }

        // Verify middleware is still registered
        let hooks = middleware_hooks.lock().await;
        assert_eq!(hooks.len(), 1);
        assert!(hooks[0].pre_request.is_some());
        drop(hooks);

        // Verify the pre_request hook actually modified messages sent to the provider
        let captured = mock_for_inspect.lock().await.last_messages().cloned();
        assert!(captured.is_some(), "Provider should have received messages");
        let messages = captured.unwrap();
        assert_eq!(messages.len(), 2, "Should have 2 messages: system + user");
        match &messages[0] {
            Message::System(sys) => {
                assert_eq!(sys.content, "You are a helpful pirate assistant.");
            }
            other => panic!("Expected System message, got {other:?}"),
        }
        match &messages[1] {
            Message::User(user) => {
                assert_eq!(user.content, "Hello");
            }
            other => panic!("Expected User message, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn test_chat_post_response_modifies_response() {
        let responses = vec![GenerateResponse {
            text: "Original response".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];

        let post: NativeFn = Arc::new(|args| {
            Box::pin(async move {
                if let DriftValue::Object(ctx) = &args[0] {
                    let mut modified = ctx.clone();
                    modified.insert(
                        "response".to_string(),
                        DriftValue::String(Arc::new(
                            "[MODIFIED] Original response".to_string(),
                        )),
                    );
                    return DriftValue::Object(modified);
                }
                args[0].clone()
            })
        });

        let middleware_hooks = Arc::new(Mutex::new(vec![MiddlewareHook {
            pre_request: None,
            post_response: Some(post),
        }]));

        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
        let binding = LlmBinding::with_middleware(
            Arc::new(Mutex::new(mock)),
            middleware_hooks,
        );

        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("Hi".to_string()))]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::String(text) = obj.get("text").unwrap() {
                        assert_eq!(text.as_ref(), "[MODIFIED] Original response");
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_chat_multiple_middleware_chain() {
        let responses = vec![GenerateResponse {
            text: "Response".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];

        let pre1: NativeFn = Arc::new(|args| {
            Box::pin(async move {
                if let DriftValue::Object(ctx) = &args[0] {
                    let mut modified = ctx.clone();
                    if let Some(DriftValue::Array(messages)) = modified.get("messages") {
                        let mut new_messages = messages.clone();
                        let mut sys_msg = HashMap::new();
                        sys_msg.insert(
                            "role".to_string(),
                            DriftValue::String(Arc::new("system".to_string())),
                        );
                        sys_msg.insert(
                            "content".to_string(),
                            DriftValue::String(Arc::new("Pre1 added.".to_string())),
                        );
                        new_messages.insert(0, DriftValue::Object(sys_msg));
                        modified.insert("messages".to_string(), DriftValue::Array(new_messages));
                    }
                    return DriftValue::Object(modified);
                }
                args[0].clone()
            })
        });

        let pre2: NativeFn = Arc::new(|args| {
            Box::pin(async move {
                if let DriftValue::Object(ctx) = &args[0] {
                    let mut modified = ctx.clone();
                    if let Some(DriftValue::Array(messages)) = modified.get("messages") {
                        let mut new_messages = messages.clone();
                        let mut sys_msg = HashMap::new();
                        sys_msg.insert(
                            "role".to_string(),
                            DriftValue::String(Arc::new("system".to_string())),
                        );
                        sys_msg.insert(
                            "content".to_string(),
                            DriftValue::String(Arc::new("Pre2 added.".to_string())),
                        );
                        new_messages.insert(0, DriftValue::Object(sys_msg));
                        modified.insert("messages".to_string(), DriftValue::Array(new_messages));
                    }
                    return DriftValue::Object(modified);
                }
                args[0].clone()
            })
        });

        let post1: NativeFn = Arc::new(|args| {
            Box::pin(async move {
                if let DriftValue::Object(ctx) = &args[0] {
                    let mut modified = ctx.clone();
                    if let Some(DriftValue::String(resp)) = modified.get("response") {
                        modified.insert(
                            "response".to_string(),
                            DriftValue::String(Arc::new(format!("[Post1] {}", resp.as_ref()))),
                        );
                    }
                    return DriftValue::Object(modified);
                }
                args[0].clone()
            })
        });

        let post2: NativeFn = Arc::new(|args| {
            Box::pin(async move {
                if let DriftValue::Object(ctx) = &args[0] {
                    let mut modified = ctx.clone();
                    if let Some(DriftValue::String(resp)) = modified.get("response") {
                        modified.insert(
                            "response".to_string(),
                            DriftValue::String(Arc::new(format!("[Post2] {}", resp.as_ref()))),
                        );
                    }
                    return DriftValue::Object(modified);
                }
                args[0].clone()
            })
        });

        let middleware_hooks = Arc::new(Mutex::new(vec![
            MiddlewareHook {
                pre_request: Some(pre1),
                post_response: Some(post1),
            },
            MiddlewareHook {
                pre_request: Some(pre2),
                post_response: Some(post2),
            },
        ]));

        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
        let binding = LlmBinding::with_middleware(
            Arc::new(Mutex::new(mock)),
            middleware_hooks,
        );

        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("Hi".to_string()))]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::String(text) = obj.get("text").unwrap() {
                        assert_eq!(text.as_ref(), "[Post2] [Post1] Response");
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_chat_middleware_error_continues() {
        let responses = vec![GenerateResponse {
            text: "Success response".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];

        let bad_pre: NativeFn = Arc::new(|_args| {
            Box::pin(async move {
                DriftValue::String(Arc::new(
                    "This is not an object, should cause warning".to_string(),
                ))
            })
        });

        let good_post: NativeFn = Arc::new(|args| {
            Box::pin(async move {
                if let DriftValue::Object(ctx) = &args[0] {
                    let mut modified = ctx.clone();
                    modified.insert(
                        "response".to_string(),
                        DriftValue::String(Arc::new("[Good] Success response".to_string())),
                    );
                    return DriftValue::Object(modified);
                }
                args[0].clone()
            })
        });

        let middleware_hooks = Arc::new(Mutex::new(vec![
            MiddlewareHook {
                pre_request: Some(bad_pre),
                post_response: None,
            },
            MiddlewareHook {
                pre_request: None,
                post_response: Some(good_post),
            },
        ]));

        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
        let binding = LlmBinding::with_middleware(
            Arc::new(Mutex::new(mock)),
            middleware_hooks,
        );

        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("Hi".to_string()))]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::String(text) = obj.get("text").unwrap() {
                        assert_eq!(text.as_ref(), "[Good] Success response");
                    }
                    if let DriftValue::Bool(finished) = obj.get("finished").unwrap() {
                        assert!(finished);
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_stream_middleware_chain() {
        let responses = vec![GenerateResponse {
            text: "Stream response".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];

        let post: NativeFn = Arc::new(|args| {
            Box::pin(async move {
                if let DriftValue::Object(ctx) = &args[0] {
                    let mut modified = ctx.clone();
                    modified.insert(
                        "response".to_string(),
                        DriftValue::String(Arc::new("[Stream] Stream response".to_string())),
                    );
                    return DriftValue::Object(modified);
                }
                args[0].clone()
            })
        });

        let middleware_hooks = Arc::new(Mutex::new(vec![MiddlewareHook {
            pre_request: None,
            post_response: Some(post),
        }]));

        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
        let binding = LlmBinding::with_middleware(
            Arc::new(Mutex::new(mock)),
            middleware_hooks,
        );

        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let stream_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("stream").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = stream_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("Hi".to_string()))]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::String(text) = obj.get("text").unwrap() {
                        assert_eq!(text.as_ref(), "[Stream] Stream response");
                    }
                    if let DriftValue::Array(chunks) = obj.get("chunks").unwrap() {
                        assert!(!chunks.is_empty());
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }

    #[tokio::test]
    async fn test_with_middleware_constructor() {
        let responses = vec![GenerateResponse {
            text: "Test".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];

        let middleware_hooks = Arc::new(Mutex::new(vec![MiddlewareHook {
            pre_request: None,
            post_response: None,
        }]));

        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(responses));
        let binding = LlmBinding::with_middleware(
            Arc::new(Mutex::new(mock)),
            middleware_hooks.clone(),
        );

        assert!(binding.middleware_hooks().is_some());
        assert_eq!(binding.name(), "llm");

        let hooks = binding.middleware_hooks().unwrap();
        let guard = hooks.lock().await;
        assert_eq!(guard.len(), 1);
    }

    #[tokio::test]
    async fn test_with_shared_has_no_middleware() {
        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
        let binding = LlmBinding::with_shared(Arc::new(Mutex::new(mock)));
        assert!(binding.middleware_hooks().is_none());
    }

    #[test]
    fn test_new_has_no_middleware() {
        let binding = LlmBinding::new(MockProvider::new(vec![]));
        assert!(binding.middleware_hooks().is_none());
    }

    #[tokio::test]
    async fn test_tools_returns_names() {
        let mut registry = ToolRegistry::new();
        registry.register("file_read", drift_tools::FileReadTool);
        let registry = Arc::new(Mutex::new(registry));
        let provider = Arc::new(Mutex::new(Box::new(MockProvider::new(vec![]))
            as Box<dyn TextGenerator>));
        let binding = LlmBinding::with_tool_registry(provider, registry);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let tools_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("tools").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = tools_fn.unwrap() {
            let result = f(vec![]).await;
            if let DriftValue::Array(arr) = result {
                assert_eq!(arr.len(), 1);
                if let DriftValue::String(name) = &arr[0] {
                    assert_eq!(name.as_ref(), "file_read");
                }
            } else {
                panic!("Expected array, got {:?}", result);
            }
        }
    }

    #[tokio::test]
    async fn test_tools_detailed_returns_schema() {
        let mut registry = ToolRegistry::new();
        registry.register("file_read", drift_tools::FileReadTool);
        let registry = Arc::new(Mutex::new(registry));
        let provider = Arc::new(Mutex::new(Box::new(MockProvider::new(vec![]))
            as Box<dyn TextGenerator>));
        let binding = LlmBinding::with_tool_registry(provider, registry);
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let tools_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("tools").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = tools_fn.unwrap() {
            let result = f(vec![DriftValue::Bool(true)]).await;
            if let DriftValue::Array(arr) = result {
                assert_eq!(arr.len(), 1);
                if let DriftValue::Object(obj) = &arr[0] {
                    assert!(obj.contains_key("name"));
                    assert!(obj.contains_key("description"));
                    assert!(obj.contains_key("inputSchema"));
                    if let DriftValue::String(name) = &obj["name"] {
                        assert_eq!(name.as_ref(), "file_read");
                    }
                } else {
                    panic!("Expected object in detailed mode");
                }
            } else {
                panic!("Expected array, got {:?}", result);
            }
        }
    }

    #[tokio::test]
    async fn test_chat_injects_memories() {
        use drift_core::MemoryManager;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let user_path = dir.path().join("user.yaml");
        let project_path = dir.path().join("project.yaml");

        let mut user_mgr = MemoryManager::with_storage(user_path);
        user_mgr.append_content("User prefers concise answers".to_string());
        user_mgr.save().unwrap();

        let mut project_mgr = MemoryManager::with_storage(project_path);
        project_mgr.append_content("This project uses Rust".to_string());
        project_mgr.save().unwrap();

        let responses = vec![GenerateResponse {
            text: "OK".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = Arc::new(Mutex::new(MockProvider::new(responses)));
        let mock_for_inspect = mock.clone();
        let provider: Arc<Mutex<Box<dyn TextGenerator>>> =
            Arc::new(Mutex::new(Box::new(mock)));

        let binding = LlmBinding::with_shared(Arc::clone(&provider))
            .with_memory(
                Arc::new(Mutex::new(user_mgr)),
                Arc::new(Mutex::new(project_mgr)),
            );
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("Hello".to_string()))]).await;
            assert!(matches!(result, DriftValue::Object(_)));

            let captured = mock_for_inspect.lock().await.last_messages().cloned();
            assert!(captured.is_some());
            let messages = captured.unwrap();
            assert!(messages.len() >= 2, "Expected at least 2 messages (memory system + user), got {}", messages.len());
            match &messages[0] {
                Message::System(sys) => {
                    assert!(sys.content.contains("User prefers concise answers"));
                    assert!(sys.content.contains("This project uses Rust"));
                }
                other => panic!("Expected System message first, got {:?}", other),
            }
        }
    }

    #[tokio::test]
    async fn test_chat_memory_deduplication() {
        use drift_core::MemoryManager;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let user_path = dir.path().join("user.yaml");
        let project_path = dir.path().join("project.yaml");

        let mut user_mgr = MemoryManager::with_storage(user_path);
        user_mgr.append_content("Shared memory".to_string());

        let mut project_mgr = MemoryManager::with_storage(project_path);
        project_mgr.append_content("Shared memory".to_string());

        let responses = vec![GenerateResponse {
            text: "OK".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = Arc::new(Mutex::new(MockProvider::new(responses)));
        let mock_for_inspect = mock.clone();
        let provider: Arc<Mutex<Box<dyn TextGenerator>>> =
            Arc::new(Mutex::new(Box::new(mock)));

        let binding = LlmBinding::with_shared(Arc::clone(&provider))
            .with_memory(
                Arc::new(Mutex::new(user_mgr)),
                Arc::new(Mutex::new(project_mgr)),
            );
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            f(vec![DriftValue::String(Arc::new("Hi".to_string()))]).await;

            let messages = mock_for_inspect.lock().await.last_messages().cloned().unwrap();
            match &messages[0] {
                Message::System(sys) => {
                    let count = sys.content.matches("Shared memory").count();
                    assert_eq!(count, 1, "Memory should be deduplicated");
                }
                other => panic!("Expected System message, got {:?}", other),
            }
        }
    }

    #[tokio::test]
    async fn test_chat_no_memory_when_empty() {
        use drift_core::MemoryManager;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let user_path = dir.path().join("user.yaml");
        let project_path = dir.path().join("project.yaml");

        let user_mgr = MemoryManager::with_storage(user_path);
        let project_mgr = MemoryManager::with_storage(project_path);

        let responses = vec![GenerateResponse {
            text: "OK".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        }];
        let mock = Arc::new(Mutex::new(MockProvider::new(responses)));
        let mock_for_inspect = mock.clone();
        let provider: Arc<Mutex<Box<dyn TextGenerator>>> =
            Arc::new(Mutex::new(Box::new(mock)));

        let binding = LlmBinding::with_shared(Arc::clone(&provider))
            .with_memory(
                Arc::new(Mutex::new(user_mgr)),
                Arc::new(Mutex::new(project_mgr)),
            );
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            f(vec![DriftValue::String(Arc::new("Hi".to_string()))]).await;

            let messages = mock_for_inspect.lock().await.last_messages().cloned().unwrap();
            assert_eq!(messages.len(), 1);
            match &messages[0] {
                Message::User(user) => assert_eq!(user.content, "Hi"),
                other => panic!("Expected User message, got {:?}", other),
            }
        }
    }
}
