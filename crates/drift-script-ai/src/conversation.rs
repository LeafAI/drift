//! Stateful conversation management for LLM interactions with tool call support.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use aisdk::core::language_model::LanguageModelResponseContentType;
use aisdk::core::messages::{Message, Messages};
use aisdk::core::tools::{ToolCallInfo, ToolDetails, ToolList, ToolResultInfo};
use drift_provider::{TextGenerator, ToolCall, create_aisdk_tool};
use drift_script::value::{DriftValue, NativeFn};
use drift_tools::ToolRegistry;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::file_read_cache::FileReadCache;
use crate::llm::{build_messages, tool_calls_to_drift};
use crate::mcp::drift_value_to_json;

/// A single tool call within an assistant message.
#[derive(Debug, Clone)]
pub struct ToolCallEntry {
    pub name: String,
    pub id: String,
    pub arguments: String,
}

/// A single message in a conversation.
#[derive(Debug, Clone)]
pub struct ConversationMessage {
    pub id: String,
    pub role: String,
    pub content: String,
    pub tool_call_id: Option<String>,
    pub tool_name: Option<String>,
    /// Tool calls associated with an assistant message.
    pub tool_calls: Option<Vec<ToolCallEntry>>,
    /// Reasoning content from thinking models (DeepSeek R1, OpenAI o1).
    /// Must be echoed back in subsequent requests.
    pub reasoning_content: Option<String>,
    pub compactable: bool,
    pub timestamp: u64,
}

impl ConversationMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            role: role.into(),
            content: content.into(),
            tool_call_id: None,
            tool_name: None,
            tool_calls: None,
            reasoning_content: None,
            compactable: true,
            timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
        }
    }

    pub fn with_tool(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            role: "tool".to_string(),
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
            tool_name: Some(tool_name.into()),
            tool_calls: None,
            reasoning_content: None,
            compactable: true,
            timestamp: SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs(),
        }
    }

    pub fn with_compactable(
        role: impl Into<String>,
        content: impl Into<String>,
        compactable: bool,
    ) -> Self {
        Self { compactable, ..Self::new(role, content) }
    }
}

/// A stateful conversation that maintains message history and handles tool call loops.
///
/// File read caching is enabled by default — repeated `file_read` calls for
/// the same file (same mtime, overlapping range) return a hint message
/// instead of re-reading from disk.
#[derive(Clone)]
pub struct Conversation {
    history: Arc<Mutex<Vec<ConversationMessage>>>,
    provider: Arc<Mutex<Box<dyn TextGenerator>>>,
    max_tool_iterations: u32,
    tool_registry: Option<Arc<Mutex<ToolRegistry>>>,
    context_limit: Arc<Mutex<Option<usize>>>,
    file_read_cache: Arc<FileReadCache>,
}

impl Conversation {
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
            context_limit: Arc::new(Mutex::new(None)),
            file_read_cache: Arc::new(FileReadCache::new()),
        }
    }

    /// Appends a message to the conversation history.
    pub async fn append(&self, role: impl Into<String>, content: impl Into<String>) {
        let mut history = self.history.lock().await;
        history.push(ConversationMessage::new(role, content));
    }

    /// Appends a message with options (e.g., compactable flag).
    pub async fn append_with_opts(
        &self,
        role: impl Into<String>,
        content: impl Into<String>,
        compactable: bool,
    ) {
        let mut history = self.history.lock().await;
        history.push(ConversationMessage::with_compactable(role, content, compactable));
    }

    /// Appends a `tool`-role message carrying the originating tool-call id and
    /// name. These must round-trip: `build_history_messages` re-emits them as the
    /// `id`/`name` of the `Message::Tool`, which strict providers (Anthropic,
    /// OpenAI) require to match the preceding `tool_use`/`tool_call` block. A
    /// missing id/name produces an unmatched tool result and a 400.
    async fn append_tool(
        &self,
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) {
        let mut history = self.history.lock().await;
        history.push(ConversationMessage::with_tool(tool_call_id, tool_name, content));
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

    /// Marks a message as uncompactable by id.
    pub async fn mark_uncompactable(&self, id: &str) -> bool {
        let mut history = self.history.lock().await;
        if let Some(msg) = history.iter_mut().find(|m| m.id == id) {
            msg.compactable = false;
            true
        } else {
            false
        }
    }

    /// Marks a message as compactable by id.
    pub async fn mark_compactable(&self, id: &str) -> bool {
        let mut history = self.history.lock().await;
        if let Some(msg) = history.iter_mut().find(|m| m.id == id) {
            msg.compactable = true;
            true
        } else {
            false
        }
    }

    /// Returns context usage statistics.
    pub async fn context_usage(&self) -> (usize, usize) {
        let history = self.history.lock().await;
        let message_count = history.len();
        let estimated_tokens: usize =
            history.iter().map(|m| (m.content.len() + m.role.len()).max(4) / 4).sum();
        (message_count, estimated_tokens)
    }

    /// Sets the context token limit. When exceeded, `send` auto-compacts.
    pub async fn set_context_limit(&self, limit: usize) {
        let mut ctx_limit = self.context_limit.lock().await;
        *ctx_limit = Some(limit);
    }

    /// Compacts the conversation history.
    ///
    /// Keeps uncompactable messages, system messages (if `keep_system`),
    /// and the most recent `keep_recent` messages. The rest are replaced
    /// with a single summary system message.
    pub async fn compact(&self, keep_recent: usize, keep_system: bool) -> usize {
        let mut history = self.history.lock().await;
        let original_len = history.len();

        if original_len <= keep_recent {
            return 0;
        }

        let recent_start = original_len.saturating_sub(keep_recent);

        // Group an assistant message that carries tool_calls together with the
        // `tool`-role result messages that immediately follow it. Strict
        // providers (Anthropic, OpenAI) require every tool_result to follow its
        // matching assistant tool_use; compacting only one side (e.g. the
        // recency boundary lands between the call and its result) would orphan a
        // tool_result and the next request would be rejected with HTTP 400.
        // `group_of[i]` maps each message to its group's leader index.
        let mut group_of = vec![0usize; original_len];
        let mut current_leader: Option<usize> = None;
        for (i, msg) in history.iter().enumerate() {
            match msg.role.as_str() {
                "tool" => group_of[i] = current_leader.unwrap_or(i),
                "assistant"
                    if msg.tool_calls.as_ref().is_some_and(|tcs| !tcs.is_empty()) =>
                {
                    current_leader = Some(i);
                    group_of[i] = i;
                }
                _ => {
                    current_leader = None;
                    group_of[i] = i;
                }
            }
        }

        // Base keep rule, then promote to group granularity: a whole group is
        // kept if ANY of its members must be kept, so a call/result pair is
        // never split across the summary boundary.
        let base_keep = |i: usize, msg: &ConversationMessage| {
            !msg.compactable || (keep_system && msg.role == "system") || i >= recent_start
        };
        let mut group_kept = vec![false; original_len];
        for (i, msg) in history.iter().enumerate() {
            if base_keep(i, msg) {
                group_kept[group_of[i]] = true;
            }
        }

        let mut compacted_indices = Vec::new();
        for i in 0..original_len {
            if !group_kept[group_of[i]] {
                compacted_indices.push(i);
            }
        }

        if compacted_indices.is_empty() {
            return 0;
        }

        let compacted_count = compacted_indices.len();
        let summary = format!("[Compacted {} earlier messages to save context]", compacted_count);

        let mut new_history: Vec<ConversationMessage> = Vec::new();
        let mut compacted_inserted = false;

        for (i, msg) in history.iter().enumerate() {
            if compacted_indices.contains(&i) {
                if !compacted_inserted {
                    new_history.push(ConversationMessage::with_compactable(
                        "system",
                        summary.clone(),
                        false,
                    ));
                    compacted_inserted = true;
                }
            } else {
                new_history.push(msg.clone());
            }
        }

        *history = new_history;
        compacted_count
    }

    /// Sends messages to the LLM, appending them to history and handling tool call loops.
    /// Returns the final response after all tool calls are resolved or max iterations is reached.
    pub async fn send(&self, messages: DriftValue, tools: Option<DriftValue>) -> DriftValue {
        let mut was_compacted = false;

        // Auto-compact if context limit exceeded
        {
            let ctx_limit = self.context_limit.lock().await;
            if let Some(limit) = *ctx_limit {
                let (_, estimated_tokens) = self.context_usage().await;
                if estimated_tokens > limit {
                    drop(ctx_limit);
                    self.compact(10, true).await;
                    was_compacted = true;
                }
            }
        }

        let (_input_messages, messages_drift) = match messages {
            DriftValue::Array(arr) => {
                if arr.is_empty() {
                    // Empty array: use existing history only
                    return self.send_with_history(tools, was_compacted).await;
                }
                let msgs = build_messages(&arr);
                (msgs, DriftValue::Array(arr))
            }
            DriftValue::Null | DriftValue::Undefined => {
                // No messages: use existing history only
                return self.send_with_history(tools, was_compacted).await;
            }
            DriftValue::String(s) => {
                let msgs =
                    vec![Message::User(aisdk::core::UserMessage { content: s.as_ref().clone() })];
                let mut msg_obj = HashMap::new();
                msg_obj
                    .insert("role".to_string(), DriftValue::String(Arc::new("user".to_string())));
                msg_obj.insert(
                    "content".to_string(),
                    DriftValue::String(Arc::new(s.as_ref().clone())),
                );
                (msgs, DriftValue::Array(vec![DriftValue::Object(msg_obj)]))
            }
            _ => {
                return make_error("send requires messages array, string, or null");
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
                        if let Some(r) = role {
                            let c = content.unwrap_or_default();
                            if r == "tool" {
                                let tool_call_id = obj.get("tool_call_id").and_then(|v| match v {
                                    DriftValue::String(s) => Some(s.as_ref().clone()),
                                    _ => None,
                                });
                                let tool_name = obj.get("name").and_then(|v| match v {
                                    DriftValue::String(s) => Some(s.as_ref().clone()),
                                    _ => None,
                                });
                                history.push(ConversationMessage {
                                    id: Uuid::new_v4().to_string(),
                                    role: r,
                                    content: c,
                                    tool_call_id,
                                    tool_name,
                                    tool_calls: None,
                                    reasoning_content: None,
                                    compactable: true,
                                    timestamp: SystemTime::now()
                                        .duration_since(UNIX_EPOCH)
                                        .unwrap_or_default()
                                        .as_secs(),
                                });
                            } else if r == "assistant" {
                                let mut conv_msg = ConversationMessage::new("assistant", c);
                                if let Some(DriftValue::String(reasoning)) =
                                    obj.get("reasoning_content")
                                {
                                    conv_msg.reasoning_content = Some(reasoning.as_ref().clone());
                                }
                                if let Some(DriftValue::Array(tool_calls)) = obj.get("tool_calls") {
                                    let mut entries = Vec::new();
                                    for tc in tool_calls {
                                        if let DriftValue::Object(tc_obj) = tc {
                                            let tc_name =
                                                tc_obj.get("name").and_then(|v| match v {
                                                    DriftValue::String(s) => {
                                                        Some(s.as_ref().clone())
                                                    }
                                                    _ => None,
                                                });
                                            let tc_id = tc_obj.get("id").and_then(|v| match v {
                                                DriftValue::String(s) => Some(s.as_ref().clone()),
                                                _ => None,
                                            });
                                            let args_str = tc_obj
                                                .get("arguments")
                                                .map(|v| {
                                                    serde_json::to_string(&drift_value_to_json(v))
                                                        .unwrap_or_default()
                                                })
                                                .unwrap_or_default();
                                            if let Some(tc_name) = tc_name {
                                                entries.push(ToolCallEntry {
                                                    name: tc_name,
                                                    id: tc_id.unwrap_or_default(),
                                                    arguments: args_str,
                                                });
                                            }
                                        }
                                    }
                                    if !entries.is_empty() {
                                        conv_msg.tool_calls = Some(entries);
                                    }
                                }
                                history.push(conv_msg);
                            } else {
                                history.push(ConversationMessage::new(r, c));
                            }
                        }
                    }
                }
            }
        }

        let tool_list = self.parse_tools(tools).await;
        let mut current_iteration = 0;
        let mut final_response_text = String::new();
        let mut final_tool_calls: Vec<ToolCall> = Vec::new();
        let mut final_reasoning_content: Option<String> = None;

        while current_iteration < self.max_tool_iterations {
            let all_messages = self.build_history_messages().await;

            let mut provider_lock = self.provider.lock().await;
            let response =
                match provider_lock.generate_text_with_tools(all_messages, tool_list.clone()).await
                {
                    Ok(r) => r,
                    Err(e) => return make_error(&e.to_string()),
                };
            drop(provider_lock);

            final_response_text = response.text.clone();
            final_tool_calls = response.tool_calls.clone();
            final_reasoning_content = response.reasoning_content.clone();

            {
                let mut history = self.history.lock().await;
                let mut conv_msg = ConversationMessage::new("assistant", &response.text);
                conv_msg.reasoning_content = response.reasoning_content.clone();
                if !response.tool_calls.is_empty() {
                    conv_msg.tool_calls = Some(
                        response
                            .tool_calls
                            .iter()
                            .map(|tc| ToolCallEntry {
                                name: tc.name.clone(),
                                id: tc.id.clone().unwrap_or_default(),
                                arguments: serde_json::to_string(&tc.arguments).unwrap_or_default(),
                            })
                            .collect(),
                    );
                }
                history.push(conv_msg);
            }

            // Terminate only when the model requested no tool calls. `is_finished`
            // must NOT end the loop here: the aisdk providers run each turn with
            // `stop_when(|_| true)`, so aisdk always reports `StopReason::Hook`
            // (is_finished == true) right after executing the requested tools.
            // Breaking on that would skip the tool-result feedback below and the
            // follow-up turn, leaving the model blind to its own tool output.
            // When tool calls are present we always feed results back and take
            // another turn; the loop is bounded by `max_tool_iterations`.
            if response.tool_calls.is_empty() {
                break;
            }

            if response.tool_results.is_empty() {
                // The provider returned tool calls but did not execute them
                // (e.g. the raw Anthropic-compatible client). Execute them
                // here against the registry so the LLM sees real output. The
                // aisdk providers execute tools internally and populate
                // `tool_results`, so they take the branch below instead — this
                // path never double-executes them.
                for tool_call in &response.tool_calls {
                    let tool_result = self.execute_uncalled_tool(tool_call).await;
                    self.append_tool(
                        tool_call.id.clone().unwrap_or_default(),
                        tool_call.name.clone(),
                        tool_result,
                    )
                    .await;
                }
            } else {
                for result in &response.tool_results {
                    let tool_result = if result.is_error {
                        format!("Tool {} failed: {}", result.name, json_content_string(&result.content))
                    } else {
                        format!(
                            "Tool {} returned: {}",
                            result.name,
                            json_content_string(&result.content)
                        )
                    };
                    self.append_tool(
                        result.id.clone().unwrap_or_default(),
                        result.name.clone(),
                        tool_result,
                    )
                    .await;
                }
            }

            current_iteration += 1;
        }

        let mut obj = HashMap::new();
        obj.insert("text".to_string(), DriftValue::String(Arc::new(final_response_text)));
        obj.insert(
            "finished".to_string(),
            DriftValue::Bool(current_iteration < self.max_tool_iterations),
        );
        obj.insert("tool_calls".to_string(), tool_calls_to_drift(&final_tool_calls));
        obj.insert("iterations".to_string(), DriftValue::Number(current_iteration as f64));
        obj.insert("compacted".to_string(), DriftValue::Bool(was_compacted));
        obj.insert(
            "reasoning_content".to_string(),
            match final_reasoning_content {
                Some(rc) => DriftValue::String(Arc::new(rc)),
                None => DriftValue::Null,
            },
        );
        DriftValue::Object(obj)
    }

    async fn send_with_history(
        &self,
        tools: Option<DriftValue>,
        was_compacted: bool,
    ) -> DriftValue {
        let tool_list = self.parse_tools(tools).await;
        let mut current_iteration = 0;
        let mut final_response_text = String::new();
        let mut final_tool_calls: Vec<ToolCall> = Vec::new();
        let mut final_reasoning_content: Option<String> = None;

        while current_iteration < self.max_tool_iterations {
            let current_messages = self.build_history_messages().await;

            let mut provider_lock = self.provider.lock().await;
            let response = match provider_lock
                .generate_text_with_tools(current_messages, tool_list.clone())
                .await
            {
                Ok(r) => r,
                Err(e) => return make_error(&e.to_string()),
            };
            drop(provider_lock);

            final_response_text = response.text.clone();
            final_tool_calls = response.tool_calls.clone();
            final_reasoning_content = response.reasoning_content.clone();

            {
                let mut history = self.history.lock().await;
                let mut conv_msg = ConversationMessage::new("assistant", &response.text);
                conv_msg.reasoning_content = response.reasoning_content.clone();
                if !response.tool_calls.is_empty() {
                    conv_msg.tool_calls = Some(
                        response
                            .tool_calls
                            .iter()
                            .map(|tc| ToolCallEntry {
                                name: tc.name.clone(),
                                id: tc.id.clone().unwrap_or_default(),
                                arguments: serde_json::to_string(&tc.arguments).unwrap_or_default(),
                            })
                            .collect(),
                    );
                }
                history.push(conv_msg);
            }

            // Terminate only when the model requested no tool calls. `is_finished`
            // must NOT end the loop here: the aisdk providers run each turn with
            // `stop_when(|_| true)`, so aisdk always reports `StopReason::Hook`
            // (is_finished == true) right after executing the requested tools.
            // Breaking on that would skip the tool-result feedback below and the
            // follow-up turn, leaving the model blind to its own tool output.
            // When tool calls are present we always feed results back and take
            // another turn; the loop is bounded by `max_tool_iterations`.
            if response.tool_calls.is_empty() {
                break;
            }

            if response.tool_results.is_empty() {
                // The provider returned tool calls but did not execute them
                // (e.g. the raw Anthropic-compatible client). Execute them
                // here against the registry so the LLM sees real output. The
                // aisdk providers execute tools internally and populate
                // `tool_results`, so they take the branch below instead — this
                // path never double-executes them.
                for tool_call in &response.tool_calls {
                    let tool_result = self.execute_uncalled_tool(tool_call).await;
                    self.append_tool(
                        tool_call.id.clone().unwrap_or_default(),
                        tool_call.name.clone(),
                        tool_result,
                    )
                    .await;
                }
            } else {
                for result in &response.tool_results {
                    let tool_result = if result.is_error {
                        format!("Tool {} failed: {}", result.name, json_content_string(&result.content))
                    } else {
                        format!(
                            "Tool {} returned: {}",
                            result.name,
                            json_content_string(&result.content)
                        )
                    };
                    self.append_tool(
                        result.id.clone().unwrap_or_default(),
                        result.name.clone(),
                        tool_result,
                    )
                    .await;
                }
            }

            current_iteration += 1;
        }

        let mut obj = HashMap::new();
        obj.insert("text".to_string(), DriftValue::String(Arc::new(final_response_text)));
        obj.insert(
            "finished".to_string(),
            DriftValue::Bool(current_iteration < self.max_tool_iterations),
        );
        obj.insert("tool_calls".to_string(), tool_calls_to_drift(&final_tool_calls));
        obj.insert("iterations".to_string(), DriftValue::Number(current_iteration as f64));
        obj.insert("compacted".to_string(), DriftValue::Bool(was_compacted));
        obj.insert(
            "reasoning_content".to_string(),
            match final_reasoning_content {
                Some(rc) => DriftValue::String(Arc::new(rc)),
                None => DriftValue::Null,
            },
        );
        DriftValue::Object(obj)
    }

    /// Executes a tool call against the conversation's registry and returns a
    /// result string for the LLM. Used only when the provider returned tool
    /// calls without executing them (the raw Anthropic-compatible client);
    /// aisdk providers execute tools themselves and surface results via
    /// `response.tool_results`, so this is never reached for them. Falls back
    /// to echoing the call when no registry is configured.
    async fn execute_uncalled_tool(&self, tool_call: &ToolCall) -> String {
        let registry = match &self.tool_registry {
            Some(r) => r,
            None => {
                return format!(
                    "Tool {} called with arguments: {}",
                    tool_call.name, tool_call.arguments
                );
            }
        };
        let guard = registry.lock().await;
        match guard.execute_checked(&tool_call.name, &tool_call.arguments) {
            Ok(v) => format!("Tool {} returned: {}", tool_call.name, json_content_string(&v)),
            Err(e) => format!("Tool {} failed: {}", tool_call.name, e),
        }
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

                let aisdk_tool = create_aisdk_tool(name, description, input_schema, move |input| {
                    let guard = match registry_arc.try_lock() {
                        Ok(g) => g,
                        Err(_) => return Err("Tool registry lock failed".to_string()),
                    };
                    if guard.get(&tool_name_owned).is_none() {
                        return Err(format!("Tool not found: {}", tool_name_owned));
                    }
                    guard
                        .execute_checked(&tool_name_owned, &input)
                        .map(|v| v.to_string())
                        .map_err(|e| e.to_string())
                });
                tools_vec.push(aisdk_tool);
            }
        }

        if tools_vec.is_empty() { None } else { Some(ToolList::new(tools_vec)) }
    }

    /// Clears all file read cache entries.
    pub fn clear_file_read_cache(&self) {
        self.file_read_cache.clear();
    }

    /// Returns (hits, misses) statistics for the file read cache.
    pub fn file_read_cache_stats(&self) -> (u64, u64) {
        self.file_read_cache.stats()
    }

    /// Read a file line range through the cache, same interface as `file_read` tool.
    ///
    /// Returns `{success, result: {path, content, total_lines, start_line, end_line}}`
    /// matching `tools.call("file_read", ...)`. On cache hit, `result.cached` is `true`
    /// and `content` is a tip message instead of file content.
    pub async fn read(&self, path: &str, start_line: usize, end_line: usize) -> DriftValue {
        let file_path = Path::new(path);

        // Check cache first. Use symlink_metadata so a symlink swap (which
        // updates the link's own mtime) invalidates instead of being masked.
        if let Ok(meta) = std::fs::symlink_metadata(file_path) {
            if let Ok(mtime) = meta.modified() {
                if let Some(cached) = self.file_read_cache.try_serve(
                    file_path,
                    mtime,
                    meta.len(),
                    start_line,
                    end_line,
                ) {
                    let content =
                        cached.get("content").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let total_lines =
                        cached.get("total_lines").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    let mut result_obj = HashMap::new();
                    result_obj
                        .insert("path".to_string(), DriftValue::String(Arc::new(path.to_string())));
                    result_obj.insert("content".to_string(), DriftValue::String(Arc::new(content)));
                    result_obj
                        .insert("total_lines".to_string(), DriftValue::Number(total_lines as f64));
                    result_obj
                        .insert("start_line".to_string(), DriftValue::Number(start_line as f64));
                    result_obj.insert("end_line".to_string(), DriftValue::Number(end_line as f64));
                    result_obj.insert("cached".to_string(), DriftValue::Bool(true));
                    return make_success(DriftValue::Object(result_obj));
                }
            }
        }

        // Cache miss: read the file directly (same logic as FileReadTool)
        if start_line < 1 {
            return make_error("start_line must be >= 1");
        }
        if start_line > end_line {
            return make_error("start_line must be <= end_line");
        }
        if !file_path.exists() {
            return make_error(&format!("file not found: {}", path));
        }
        if !file_path.is_file() {
            return make_error(&format!("not a file: {}", path));
        }

        let content = match std::fs::read_to_string(file_path) {
            Ok(c) => c,
            Err(e) => return make_error(&format!("failed to read {}: {}", path, e)),
        };

        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let start = (start_line - 1).min(total);
        let end = end_line.min(total);
        let sliced = if start < end { lines[start..end].join("\n") } else { String::new() };

        // Update cache after successful read
        if let Ok(meta) = std::fs::symlink_metadata(file_path) {
            if let Ok(mtime) = meta.modified() {
                self.file_read_cache.update(
                    file_path.to_path_buf(),
                    mtime,
                    meta.len(),
                    path.to_string(),
                    start_line,
                    end_line,
                    total,
                );
            }
        }

        let mut result_obj = HashMap::new();
        result_obj.insert("path".to_string(), DriftValue::String(Arc::new(path.to_string())));
        result_obj.insert("content".to_string(), DriftValue::String(Arc::new(sliced)));
        result_obj.insert("total_lines".to_string(), DriftValue::Number(total as f64));
        result_obj.insert("start_line".to_string(), DriftValue::Number(start_line as f64));
        result_obj.insert("end_line".to_string(), DriftValue::Number(end_line as f64));
        make_success(DriftValue::Object(result_obj))
    }

    async fn build_history_messages(&self) -> Messages {
        let history = self.history.lock().await;
        let mut messages = Vec::new();
        for msg in history.iter() {
            match msg.role.as_str() {
                "system" => messages.push(Message::System(aisdk::core::SystemMessage {
                    content: msg.content.clone(),
                })),
                "user" => messages
                    .push(Message::User(aisdk::core::UserMessage { content: msg.content.clone() })),
                "assistant" => {
                    if let Some(ref reasoning) = msg.reasoning_content {
                        // Emit ONE message with reasoning + text + all tool_calls.
                        // ReasonedResponse → single ChatMessage, no split-then-merge.
                        let tool_infos: Vec<ToolCallInfo> = msg
                            .tool_calls
                            .as_ref()
                            .map(|tcs| {
                                tcs.iter()
                                    .map(|tc| {
                                        let mut info = ToolCallInfo::new(tc.name.clone());
                                        info.id(tc.id.clone());
                                        if let Ok(args) = serde_json::from_str(&tc.arguments) {
                                            info.input(args);
                                        }
                                        info
                                    })
                                    .collect()
                            })
                            .unwrap_or_default();
                        messages.push(Message::Assistant(aisdk::core::AssistantMessage {
                            content: LanguageModelResponseContentType::ReasonedResponse {
                                reasoning: reasoning.clone(),
                                text: msg.content.clone(),
                                tool_calls: tool_infos,
                                extensions: aisdk::extensions::Extensions::default(),
                            },
                            usage: None,
                        }));
                    } else {
                        messages.push(Message::Assistant(aisdk::core::AssistantMessage {
                            content: LanguageModelResponseContentType::Text(msg.content.clone()),
                            usage: None,
                        }));
                        if let Some(tool_calls) = &msg.tool_calls {
                            for tc in tool_calls {
                                let mut tool_info = ToolCallInfo::new(tc.name.clone());
                                tool_info.id(tc.id.clone());
                                if let Ok(args) = serde_json::from_str(&tc.arguments) {
                                    tool_info.input(args);
                                }
                                messages.push(Message::Assistant(aisdk::core::AssistantMessage {
                                    content: LanguageModelResponseContentType::ToolCall(tool_info),
                                    usage: None,
                                }));
                            }
                        }
                    }
                }
                "tool" => messages.push(Message::Tool(ToolResultInfo {
                    tool: ToolDetails {
                        name: msg.tool_name.clone().unwrap_or_else(|| "unknown".to_string()),
                        id: msg.tool_call_id.clone().unwrap_or_default(),
                    },
                    output: Ok(serde_json::json!({"content": msg.content})),
                })),
                _ => {}
            }
        }
        messages
    }
}

/// Attempt to serve a `file_read` tool call from the cache.
///
/// Returns `Some(Ok(json_string))` on cache hit (with a hint message),
/// or `None` on miss (caller should execute the tool normally).
#[allow(dead_code)]
fn try_serve_file_read_cache(cache: &FileReadCache, input: &str) -> Option<Result<String, String>> {
    let parsed: serde_json::Value = serde_json::from_str(input).ok()?;
    let path_str = parsed.get("path")?.as_str()?;
    let path = Path::new(path_str);
    let start_line = parsed.get("start_line").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
    let end_line = parsed.get("end_line").and_then(|v| v.as_u64())? as usize;
    let meta = std::fs::symlink_metadata(path).ok()?;
    let mtime = meta.modified().ok()?;

    cache.try_serve(path, mtime, meta.len(), start_line, end_line).map(|json| Ok(json.to_string()))
}

/// Update the file read cache after a successful tool execution.
#[allow(dead_code)]
fn update_file_read_cache(cache: &FileReadCache, input: &str, result: &str) {
    let parsed_input: serde_json::Value = match serde_json::from_str(input) {
        Ok(v) => v,
        Err(_) => return,
    };
    let path_str = match parsed_input.get("path").and_then(|v| v.as_str()) {
        Some(p) => p,
        None => return,
    };
    let path = Path::new(path_str);
    let start_line = parsed_input.get("start_line").and_then(|v| v.as_u64()).unwrap_or(1) as usize;
    let end_line = parsed_input.get("end_line").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

    let parsed_result: serde_json::Value = match serde_json::from_str(result) {
        Ok(v) => v,
        Err(_) => return,
    };
    let total_lines =
        parsed_result.get("total_lines").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(_) => return,
    };
    let mtime = match meta.modified() {
        Ok(t) => t,
        Err(_) => return,
    };

    cache.update(
        path.to_path_buf(),
        mtime,
        meta.len(),
        path_str.to_string(),
        start_line,
        end_line,
        total_lines,
    );
}

/// Renders a tool-result JSON value as a string for the LLM: unwraps a bare
/// JSON string (so the model sees the raw text, not a quoted literal) and
/// serializes anything else.
fn json_content_string(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn make_error(message: &str) -> DriftValue {
    let mut obj = HashMap::new();
    obj.insert("success".to_string(), DriftValue::Bool(false));
    obj.insert("error".to_string(), DriftValue::String(Arc::new(message.to_string())));
    DriftValue::Object(obj)
}

fn make_success(result: DriftValue) -> DriftValue {
    let mut obj = HashMap::new();
    obj.insert("success".to_string(), DriftValue::Bool(true));
    obj.insert("result".to_string(), result);
    DriftValue::Object(obj)
}

/// Format messages as an OpenAI-style chat completions request body for debugging.
/// This matches the JSON payload format that most LLM providers receive over the wire.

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
            let compactable = match args.get(2) {
                Some(DriftValue::Object(opts)) => opts
                    .get("compactable")
                    .and_then(|v| match v {
                        DriftValue::Bool(b) => Some(*b),
                        _ => None,
                    })
                    .unwrap_or(true),
                _ => true,
            };
            conv.append_with_opts(role, content, compactable).await;
            let mut result = HashMap::new();
            result.insert("success".to_string(), DriftValue::Bool(true));
            DriftValue::Object(result)
        })
    });

    let conv_messages = Arc::clone(&conversation);
    let messages_fn: NativeFn = Arc::new(move |_args| {
        let conv = Arc::clone(&conv_messages);
        Box::pin(async move {
            let history = conv.history().await;
            let result: Vec<DriftValue> = history
                .into_iter()
                .map(|msg| {
                    let mut msg_obj = HashMap::new();
                    msg_obj.insert("id".to_string(), DriftValue::String(Arc::new(msg.id)));
                    msg_obj.insert("role".to_string(), DriftValue::String(Arc::new(msg.role)));
                    msg_obj
                        .insert("content".to_string(), DriftValue::String(Arc::new(msg.content)));
                    msg_obj.insert("compactable".to_string(), DriftValue::Bool(msg.compactable));
                    msg_obj
                        .insert("timestamp".to_string(), DriftValue::Number(msg.timestamp as f64));
                    if let Some(tool_call_id) = &msg.tool_call_id {
                        msg_obj.insert(
                            "tool_call_id".to_string(),
                            DriftValue::String(Arc::new(tool_call_id.clone())),
                        );
                    }
                    if let Some(tool_name) = &msg.tool_name {
                        msg_obj.insert(
                            "name".to_string(),
                            DriftValue::String(Arc::new(tool_name.clone())),
                        );
                    }
                    if let Some(tool_calls) = &msg.tool_calls {
                        let tc_array: Vec<DriftValue> = tool_calls
                            .iter()
                            .map(|tc| {
                                let mut tc_obj = HashMap::new();
                                tc_obj.insert(
                                    "name".to_string(),
                                    DriftValue::String(Arc::new(tc.name.clone())),
                                );
                                tc_obj.insert(
                                    "id".to_string(),
                                    DriftValue::String(Arc::new(tc.id.clone())),
                                );
                                tc_obj.insert(
                                    "arguments".to_string(),
                                    DriftValue::String(Arc::new(tc.arguments.clone())),
                                );
                                DriftValue::Object(tc_obj)
                            })
                            .collect();
                        msg_obj.insert("tool_calls".to_string(), DriftValue::Array(tc_array));
                    }
                    DriftValue::Object(msg_obj)
                })
                .collect();
            DriftValue::Array(result)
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
                    msg_obj.insert("role".to_string(), DriftValue::String(Arc::new(msg.role)));
                    msg_obj
                        .insert("content".to_string(), DriftValue::String(Arc::new(msg.content)));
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

    let conv_mark_uncompactable = Arc::clone(&conversation);
    let mark_uncompactable_fn: NativeFn = Arc::new(move |args| {
        let conv = Arc::clone(&conv_mark_uncompactable);
        Box::pin(async move {
            let id = match args.first() {
                Some(DriftValue::String(s)) => s.as_ref().clone(),
                _ => return make_error("markUncompactable requires message id"),
            };
            let success = conv.mark_uncompactable(&id).await;
            let mut result = HashMap::new();
            result.insert("success".to_string(), DriftValue::Bool(success));
            DriftValue::Object(result)
        })
    });

    let conv_mark_compactable = Arc::clone(&conversation);
    let mark_compactable_fn: NativeFn = Arc::new(move |args| {
        let conv = Arc::clone(&conv_mark_compactable);
        Box::pin(async move {
            let id = match args.first() {
                Some(DriftValue::String(s)) => s.as_ref().clone(),
                _ => return make_error("markCompactable requires message id"),
            };
            let success = conv.mark_compactable(&id).await;
            let mut result = HashMap::new();
            result.insert("success".to_string(), DriftValue::Bool(success));
            DriftValue::Object(result)
        })
    });

    let conv_compact = Arc::clone(&conversation);
    let compact_fn: NativeFn = Arc::new(move |args| {
        let conv = Arc::clone(&conv_compact);
        Box::pin(async move {
            let mut keep_recent = 10;
            let mut keep_system = true;

            if let Some(DriftValue::Object(opts)) = args.first() {
                if let Some(DriftValue::Number(n)) = opts.get("keepRecent") {
                    keep_recent = *n as usize;
                }
                if let Some(DriftValue::Bool(b)) = opts.get("keepSystem") {
                    keep_system = *b;
                }
            }

            let compacted = conv.compact(keep_recent, keep_system).await;
            let mut result = HashMap::new();
            result.insert("compacted".to_string(), DriftValue::Number(compacted as f64));
            DriftValue::Object(result)
        })
    });

    let conv_context_usage = Arc::clone(&conversation);
    let context_usage_fn: NativeFn = Arc::new(move |_args| {
        let conv = Arc::clone(&conv_context_usage);
        Box::pin(async move {
            let (message_count, estimated_tokens) = conv.context_usage().await;
            let mut result = HashMap::new();
            result.insert("messageCount".to_string(), DriftValue::Number(message_count as f64));
            result
                .insert("estimatedTokens".to_string(), DriftValue::Number(estimated_tokens as f64));
            DriftValue::Object(result)
        })
    });

    let conv_set_context_limit = Arc::clone(&conversation);
    let set_context_limit_fn: NativeFn = Arc::new(move |args| {
        let conv = Arc::clone(&conv_set_context_limit);
        Box::pin(async move {
            let limit = match args.first() {
                Some(DriftValue::Number(n)) => *n as usize,
                _ => return make_error("setContextLimit requires a number"),
            };
            conv.set_context_limit(limit).await;
            let mut result = HashMap::new();
            result.insert("success".to_string(), DriftValue::Bool(true));
            DriftValue::Object(result)
        })
    });

    let conv_clear_cache = Arc::clone(&conversation);
    let clear_cache_fn: NativeFn = Arc::new(move |_args| {
        let conv = Arc::clone(&conv_clear_cache);
        Box::pin(async move {
            conv.clear_file_read_cache();
            let mut result = HashMap::new();
            result.insert("success".to_string(), DriftValue::Bool(true));
            DriftValue::Object(result)
        })
    });

    let conv_cache_stats = Arc::clone(&conversation);
    let cache_stats_fn: NativeFn = Arc::new(move |_args| {
        let conv = Arc::clone(&conv_cache_stats);
        Box::pin(async move {
            let (hits, misses) = conv.file_read_cache_stats();
            let mut result = HashMap::new();
            result.insert("hits".to_string(), DriftValue::Number(hits as f64));
            result.insert("misses".to_string(), DriftValue::Number(misses as f64));
            DriftValue::Object(result)
        })
    });

    let conv_read = Arc::clone(&conversation);
    let read_fn: NativeFn = Arc::new(move |args| {
        let conv = Arc::clone(&conv_read);
        Box::pin(async move {
            let obj = match args.first() {
                Some(DriftValue::Object(o)) => o,
                _ => return make_error("read requires an object with path, start_line, end_line"),
            };
            let path = match obj.get("path") {
                Some(DriftValue::String(s)) => s.as_ref().clone(),
                _ => return make_error("read requires path string in object"),
            };
            let start_line = match obj.get("start_line") {
                Some(DriftValue::Number(n)) => *n as usize,
                _ => return make_error("read requires start_line number in object"),
            };
            let end_line = match obj.get("end_line") {
                Some(DriftValue::Number(n)) => *n as usize,
                _ => return make_error("read requires end_line number in object"),
            };
            conv.read(&path, start_line, end_line).await
        })
    });

    obj.insert("send".to_string(), DriftValue::NativeFunction(send_fn));
    obj.insert("append".to_string(), DriftValue::NativeFunction(append_fn));
    obj.insert("messages".to_string(), DriftValue::NativeFunction(messages_fn));
    obj.insert("history".to_string(), DriftValue::NativeFunction(history_fn));
    obj.insert("clear".to_string(), DriftValue::NativeFunction(clear_fn));
    obj.insert("markUncompactable".to_string(), DriftValue::NativeFunction(mark_uncompactable_fn));
    obj.insert("markCompactable".to_string(), DriftValue::NativeFunction(mark_compactable_fn));
    obj.insert("compact".to_string(), DriftValue::NativeFunction(compact_fn));
    obj.insert("contextUsage".to_string(), DriftValue::NativeFunction(context_usage_fn));
    obj.insert("setContextLimit".to_string(), DriftValue::NativeFunction(set_context_limit_fn));
    obj.insert("clearFileReadCache".to_string(), DriftValue::NativeFunction(clear_cache_fn));
    obj.insert("fileReadCacheStats".to_string(), DriftValue::NativeFunction(cache_stats_fn));
    obj.insert("read".to_string(), DriftValue::NativeFunction(read_fn));

    obj
}
