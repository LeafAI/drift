//! AI primitive bindings for Drift Script.
//!
//! This crate provides native function bindings for B2 AI primitives,
//! enabling Drift Script to interact with ACP sessions, MCP tools,
//! LLM providers, and workflow engines.

use std::sync::Arc;

use drift_core::SessionManager;
use drift_provider::TextGenerator;
use drift_script::{BindingRegistry, Environment};
use drift_tools::McpClientManager;
use tokio::sync::Mutex;

pub mod acp;
pub mod conversation;
pub mod extensions;
pub mod file_read_cache;
pub mod llm;
pub mod mcp;
pub mod memory;
pub mod tools;
pub mod workflow;

pub use acp::AcpBinding;
pub use conversation::{Conversation, ConversationMessage};
pub use file_read_cache::FileReadCache;
pub use extensions::{ExtensionsBinding, MiddlewareHook};
pub use llm::LlmBinding;
pub use mcp::McpBinding;
pub use memory::MemoryBinding;
pub use tools::ToolsBinding;
pub use workflow::WorkflowBinding;

/// Main entry point for AI primitive bindings.
///
/// This struct holds all binding providers and provides convenience methods
/// for registering them with a `BindingRegistry`.
pub struct DriftScriptAi {
    acp: Option<AcpBinding>,
    mcp: Option<McpBinding>,
    llm: Option<LlmBinding>,
    workflow: Option<WorkflowBinding>,
    extensions: Option<ExtensionsBinding>,
    tools: Option<ToolsBinding>,
    memory: Option<MemoryBinding>,
}

impl DriftScriptAi {
    /// Creates a new `DriftScriptAi` builder with no bindings configured.
    pub fn builder() -> DriftScriptAiBuilder {
        DriftScriptAiBuilder::default()
    }

    /// Creates a new `DriftScriptAi` with all default in-memory bindings.
    ///
    /// This is convenient for testing and for cases where you don't need
    /// to share state with other parts of the application.
    pub fn with_defaults<G: TextGenerator + 'static>(provider: G) -> Self {
        let boxed: Box<dyn TextGenerator> = Box::new(provider);
        Self::builder()
            .with_acp(Arc::new(SessionManager::new()))
            .with_mcp(Arc::new(McpClientManager::new()))
            .with_llm(Arc::new(Mutex::new(boxed)))
            .with_workflow()
            .with_extensions()
            .build()
    }

    /// Registers all configured bindings with the given `BindingRegistry`.
    pub fn register_all(&self, registry: &mut BindingRegistry) {
        if let Some(acp) = &self.acp {
            registry.register(Box::new((*acp).clone()));
        }
        if let Some(mcp) = &self.mcp {
            registry.register(Box::new((*mcp).clone()));
        }
        if let Some(llm) = &self.llm {
            registry.register(Box::new((*llm).clone()));
        }
        if let Some(workflow) = &self.workflow {
            registry.register(Box::new((*workflow).clone()));
        }
        if let Some(extensions) = &self.extensions {
            registry.register(Box::new((*extensions).clone()));
        }
        if let Some(tools) = &self.tools {
            registry.register(Box::new(tools.clone()));
        }
        if let Some(memory) = &self.memory {
            registry.register(Box::new((*memory).clone()));
        }
    }

    /// Injects all configured bindings into the given `Environment`.
    ///
    /// This is a convenience method that creates a temporary `BindingRegistry`,
    /// registers all bindings, and injects them into the environment.
    pub fn inject_all(&self, env: &Arc<Environment>) {
        let mut registry = BindingRegistry::default();
        self.register_all(&mut registry);
        registry.inject_all(env);
    }

    /// Returns a reference to the ACP binding, if configured.
    pub fn acp(&self) -> Option<&AcpBinding> {
        self.acp.as_ref()
    }

    /// Returns a reference to the MCP binding, if configured.
    pub fn mcp(&self) -> Option<&McpBinding> {
        self.mcp.as_ref()
    }

    /// Returns a reference to the LLM binding, if configured.
    pub fn llm(&self) -> Option<&LlmBinding> {
        self.llm.as_ref()
    }

    /// Returns a reference to the workflow binding, if configured.
    pub fn workflow(&self) -> Option<&WorkflowBinding> {
        self.workflow.as_ref()
    }

    /// Returns a reference to the extensions binding, if configured.
    pub fn extensions(&self) -> Option<&ExtensionsBinding> {
        self.extensions.as_ref()
    }

    /// Returns a reference to the tools binding, if configured.
    pub fn tools(&self) -> Option<&ToolsBinding> {
        self.tools.as_ref()
    }

    /// Returns a reference to the memory binding, if configured.
    pub fn memory(&self) -> Option<&MemoryBinding> {
        self.memory.as_ref()
    }
}

/// Builder for `DriftScriptAi`.
///
/// Allows configuring which bindings to enable and sharing state
/// with other parts of the application.
#[derive(Default)]
pub struct DriftScriptAiBuilder {
    acp: Option<AcpBinding>,
    mcp: Option<McpBinding>,
    llm: Option<LlmBinding>,
    workflow: Option<WorkflowBinding>,
    extensions: Option<ExtensionsBinding>,
    memory: Option<MemoryBinding>,
}

impl DriftScriptAiBuilder {
    /// Enables ACP bindings with the given `SessionManager`.
    pub fn with_acp(mut self, session_manager: Arc<SessionManager>) -> Self {
        self.acp = Some(AcpBinding::with_shared(session_manager));
        self
    }

    /// Enables MCP bindings with the given `McpClientManager`.
    pub fn with_mcp(mut self, manager: Arc<McpClientManager>) -> Self {
        self.mcp = Some(McpBinding::with_shared(manager));
        self
    }

    /// Enables MCP bindings with a pre-configured `McpBinding`.
    pub fn with_mcp_binding(mut self, binding: McpBinding) -> Self {
        self.mcp = Some(binding);
        self
    }

    /// Enables LLM bindings with the given `TextGenerator`.
    pub fn with_llm(mut self, provider: Arc<Mutex<Box<dyn TextGenerator>>>) -> Self {
        self.llm = Some(LlmBinding::with_shared(provider));
        self
    }

    /// Enables LLM bindings with shared middleware hooks.
    pub fn with_llm_and_middleware(
        mut self,
        provider: Arc<Mutex<Box<dyn TextGenerator>>>,
        middleware_hooks: Arc<Mutex<Vec<MiddlewareHook>>>,
    ) -> Self {
        self.llm = Some(LlmBinding::with_middleware(provider, middleware_hooks));
        self
    }

    /// Enables workflow bindings.
    pub fn with_workflow(mut self) -> Self {
        self.workflow = Some(WorkflowBinding::new());
        self
    }

    /// Enables extensions bindings.
    pub fn with_extensions(mut self) -> Self {
        self.extensions = Some(ExtensionsBinding::new());
        self
    }

    /// Enables extensions bindings with a shared tool registry.
    pub fn with_tool_registry(mut self, tool_registry: Arc<Mutex<drift_tools::ToolRegistry>>) -> Self {
        self.extensions = Some(ExtensionsBinding::with_shared_tool_registry(tool_registry));
        self
    }

    /// Enables memory bindings with auto-resolved storage paths.
    pub fn with_memory(mut self) -> Self {
        self.memory = MemoryBinding::new();
        self
    }

    /// Enables memory bindings with explicit managers.
    pub fn with_memory_binding(mut self, binding: MemoryBinding) -> Self {
        self.memory = Some(binding);
        self
    }

    /// Builds the `DriftScriptAi` instance.
    pub fn build(self) -> DriftScriptAi {
        let memory = self.memory.or_else(MemoryBinding::new);

        let llm = match (self.llm, &self.extensions) {
            (Some(llm_binding), Some(extensions)) => {
                let middleware_hooks = if llm_binding.middleware_hooks().is_none() {
                    Some(extensions.middleware_hooks())
                } else {
                    llm_binding.middleware_hooks()
                };
                let tool_registry = if llm_binding.tool_registry().is_none() {
                    Some(extensions.tool_registry())
                } else {
                    llm_binding.tool_registry()
                };
                let mut binding = match (middleware_hooks, tool_registry) {
                    (Some(hooks), Some(reg)) => {
                        LlmBinding::with_middleware_and_registry(
                            llm_binding.provider(),
                            hooks,
                            reg,
                        )
                    }
                    (Some(hooks), None) => {
                        LlmBinding::with_middleware(llm_binding.provider(), hooks)
                    }
                    (None, Some(reg)) => {
                        LlmBinding::with_tool_registry(llm_binding.provider(), reg)
                    }
                    (None, None) => llm_binding,
                };
                if let Some(ref mem) = memory {
                    binding = binding.with_memory(mem.user_manager(), mem.project_manager());
                }
                Some(binding)
            }
            (Some(llm_binding), None) => {
                let mut binding = llm_binding;
                if let Some(ref mem) = memory {
                    binding = binding.with_memory(mem.user_manager(), mem.project_manager());
                }
                Some(binding)
            }
            (None, _) => None,
        };

        let tools = self.extensions.as_ref().map(|ext| {
            ToolsBinding::with_registry(ext.tool_registry())
        });

        DriftScriptAi {
            acp: self.acp,
            mcp: self.mcp,
            llm,
            workflow: self.workflow,
            extensions: self.extensions,
            tools,
            memory,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use drift_provider::{GenerateResponse, MockProvider};
    use drift_script::BindingProvider;
    use drift_script::value::DriftValue;

    #[test]
    fn test_builder_creates_empty_bindings() {
        let ai = DriftScriptAi::builder().build();
        assert!(ai.acp().is_none());
        assert!(ai.mcp().is_none());
        assert!(ai.llm().is_none());
        assert!(ai.workflow().is_none());
        assert!(ai.extensions().is_none());
    }

    #[test]
    fn test_builder_with_extensions() {
        let ai = DriftScriptAi::builder().with_extensions().build();
        assert!(ai.extensions().is_some());
        assert_eq!(ai.extensions().unwrap().name(), "extensions");
    }

    #[test]
    fn test_builder_with_tool_registry() {
        use drift_tools::ToolRegistry;
        let tool_registry = Arc::new(Mutex::new(ToolRegistry::new()));
        let ai = DriftScriptAi::builder()
            .with_tool_registry(Arc::clone(&tool_registry))
            .build();
        assert!(ai.extensions().is_some());
    }

    #[test]
    fn test_builder_with_all_bindings() {
        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
        let ai = DriftScriptAi::builder()
            .with_acp(Arc::new(SessionManager::new()))
            .with_mcp(Arc::new(McpClientManager::new()))
            .with_llm(Arc::new(Mutex::new(mock)))
            .with_workflow()
            .with_extensions()
            .build();

        assert!(ai.acp().is_some());
        assert!(ai.mcp().is_some());
        assert!(ai.llm().is_some());
        assert!(ai.workflow().is_some());
        assert!(ai.extensions().is_some());

        assert_eq!(ai.acp().unwrap().name(), "acp");
        assert_eq!(ai.mcp().unwrap().name(), "mcp");
        assert_eq!(ai.llm().unwrap().name(), "llm");
        assert_eq!(ai.workflow().unwrap().name(), "workflow");
        assert_eq!(ai.extensions().unwrap().name(), "extensions");
    }

    #[test]
    fn test_with_defaults_creates_all_bindings() {
        let ai = DriftScriptAi::with_defaults(MockProvider::new(vec![]));
        assert!(ai.acp().is_some());
        assert!(ai.mcp().is_some());
        assert!(ai.llm().is_some());
        assert!(ai.workflow().is_some());
        assert!(ai.extensions().is_some());
    }

    #[test]
    fn test_register_all_adds_all_bindings() {
        let ai = DriftScriptAi::with_defaults(MockProvider::new(vec![]));
        let mut registry = BindingRegistry::default();
        ai.register_all(&mut registry);

        let env = Arc::new(Environment::new());
        registry.inject_all(&env);

        assert!(env.get("acp").is_some());
        assert!(env.get("mcp").is_some());
        assert!(env.get("llm").is_some());
        assert!(env.get("workflow").is_some());
        assert!(env.get("extensions").is_some());
    }

    #[tokio::test]
    async fn test_inject_all_adds_bindings_to_env() {
        let ai = DriftScriptAi::with_defaults(MockProvider::new(vec![]));
        let env = Arc::new(Environment::new());
        ai.inject_all(&env);

        assert!(env.get("acp").is_some());
        assert!(env.get("mcp").is_some());
        assert!(env.get("llm").is_some());
        assert!(env.get("workflow").is_some());
        assert!(env.get("extensions").is_some());
    }

    #[tokio::test]
    async fn test_extensions_inject_adds_tool_register() {
        let ai = DriftScriptAi::builder().with_extensions().build();
        let env = Arc::new(Environment::new());
        ai.inject_all(&env);

        let extensions = env.get("extensions").unwrap();
        if let DriftValue::Object(ext_obj) = extensions {
            if let DriftValue::Object(tool_obj) = ext_obj.get("tool").unwrap() {
                assert!(tool_obj.contains_key("register"));
            }
        }
    }

    #[tokio::test]
    async fn test_extensions_inject_adds_provider_register() {
        let ai = DriftScriptAi::builder().with_extensions().build();
        let env = Arc::new(Environment::new());
        ai.inject_all(&env);

        let extensions = env.get("extensions").unwrap();
        if let DriftValue::Object(ext_obj) = extensions {
            if let DriftValue::Object(provider_obj) = ext_obj.get("provider").unwrap() {
                assert!(provider_obj.contains_key("register"));
            }
        }
    }

    #[tokio::test]
    async fn test_extensions_inject_adds_llm_use() {
        let ai = DriftScriptAi::builder().with_extensions().build();
        let env = Arc::new(Environment::new());
        ai.inject_all(&env);

        let extensions = env.get("extensions").unwrap();
        if let DriftValue::Object(ext_obj) = extensions {
            if let DriftValue::Object(llm_obj) = ext_obj.get("llm").unwrap() {
                assert!(llm_obj.contains_key("use"));
            }
        }
    }

    #[test]
    fn test_builder_partial_bindings() {
        let ai = DriftScriptAi::builder()
            .with_acp(Arc::new(SessionManager::new()))
            .with_workflow()
            .build();

        assert!(ai.acp().is_some());
        assert!(ai.mcp().is_none());
        assert!(ai.llm().is_none());
        assert!(ai.workflow().is_some());
    }

    #[test]
    fn test_register_all_with_partial_bindings() {
        let ai = DriftScriptAi::builder()
            .with_acp(Arc::new(SessionManager::new()))
            .with_workflow()
            .build();

        let mut registry = BindingRegistry::default();
        ai.register_all(&mut registry);

        let env = Arc::new(Environment::new());
        registry.inject_all(&env);

        assert!(env.get("acp").is_some());
        assert!(env.get("workflow").is_some());
        assert!(env.get("mcp").is_none());
        assert!(env.get("llm").is_none());
    }

    #[tokio::test]
    async fn test_acp_create_session_via_registry() {
        let ai = DriftScriptAi::builder()
            .with_acp(Arc::new(SessionManager::new()))
            .build();

        let env = Arc::new(Environment::new());
        ai.inject_all(&env);

        let acp_obj = env.get("acp").unwrap();
        match acp_obj {
            DriftValue::Object(obj) => {
                let create_fn = obj.get("create").unwrap();
                match create_fn {
                    DriftValue::NativeFunction(f) => {
                        let result = f(vec![
                            DriftValue::String(Arc::new("test-session".to_string())),
                        ])
                        .await;
                        match result {
                            DriftValue::Object(res_obj) => {
                                assert!(matches!(
                                    res_obj.get("success").unwrap(),
                                    DriftValue::Bool(true)
                                ));
                            }
                            _ => panic!("Expected Object result"),
                        }
                    }
                    _ => panic!("Expected NativeFunction"),
                }
            }
            _ => panic!("Expected Object for acp"),
        }
    }

    #[tokio::test]
    async fn test_llm_chat_via_registry() {
        let response = GenerateResponse {
            text: "Hello from mock!".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        };
        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![response]));

        let ai = DriftScriptAi::builder()
            .with_llm(Arc::new(Mutex::new(mock)))
            .build();

        let env = Arc::new(Environment::new());
        ai.inject_all(&env);

        let llm_obj = env.get("llm").unwrap();
        match llm_obj {
            DriftValue::Object(obj) => {
                let chat_fn = obj.get("chat").unwrap();
                match chat_fn {
                    DriftValue::NativeFunction(f) => {
                        let messages = vec![DriftValue::Object({
                            let mut m = std::collections::HashMap::new();
                            m.insert(
                                "role".to_string(),
                                DriftValue::String(Arc::new("user".to_string())),
                            );
                            m.insert(
                                "content".to_string(),
                                DriftValue::String(Arc::new("Hello!".to_string())),
                            );
                            m
                        })];
                        let result = f(vec![DriftValue::Array(messages)]).await;
                        match result {
                            DriftValue::Object(res_obj) => {
                                if let DriftValue::String(text) =
                                    res_obj.get("text").unwrap()
                                {
                                    assert_eq!(text.as_ref(), "Hello from mock!");
                                }
                                if let DriftValue::Bool(finished) =
                                    res_obj.get("finished").unwrap()
                                {
                                    assert!(finished);
                                }
                            }
                            _ => panic!("Expected Object result"),
                        }
                    }
                    _ => panic!("Expected NativeFunction"),
                }
            }
            _ => panic!("Expected Object for llm"),
        }
    }

    #[tokio::test]
    async fn test_workflow_define_via_registry() {
        let ai = DriftScriptAi::builder().with_workflow().build();
        let env = Arc::new(Environment::new());
        ai.inject_all(&env);

        let workflow_obj = env.get("workflow").unwrap();
        match workflow_obj {
            DriftValue::Object(obj) => {
                let define_fn = obj.get("define").unwrap();
                match define_fn {
                    DriftValue::NativeFunction(f) => {
                        let mut step_obj = std::collections::HashMap::new();
                        step_obj.insert(
                            "id".to_string(),
                            DriftValue::String(Arc::new("step1".to_string())),
                        );
                        step_obj.insert(
                            "type".to_string(),
                            DriftValue::String(Arc::new("initialize".to_string())),
                        );

                        let result = f(vec![
                            DriftValue::String(Arc::new("reg-test".to_string())),
                            DriftValue::Array(vec![DriftValue::Object(step_obj)]),
                        ])
                        .await;
                        match result {
                            DriftValue::Object(res_obj) => {
                                assert!(matches!(
                                    res_obj.get("success").unwrap(),
                                    DriftValue::Bool(true)
                                ));
                            }
                            _ => panic!("Expected Object result"),
                        }
                    }
                    _ => panic!("Expected NativeFunction"),
                }
            }
            _ => panic!("Expected Object for workflow"),
        }
    }

    #[test]
    fn test_builder_auto_shares_middleware_hooks() {
        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
        let ai = DriftScriptAi::builder()
            .with_llm(Arc::new(Mutex::new(mock)))
            .with_extensions()
            .build();

        assert!(ai.llm().is_some());
        assert!(ai.extensions().is_some());
        assert!(ai.llm().unwrap().middleware_hooks().is_some());

        let llm_middleware = ai.llm().unwrap().middleware_hooks().unwrap();
        let ext_middleware = ai.extensions().unwrap().middleware_hooks();

        assert!(Arc::ptr_eq(&llm_middleware, &ext_middleware));
    }

    #[test]
    fn test_builder_with_llm_and_middleware() {
        use crate::extensions::MiddlewareHook;

        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
        let middleware_hooks = Arc::new(Mutex::new(vec![MiddlewareHook {
            pre_request: None,
            post_response: None,
        }]));

        let ai = DriftScriptAi::builder()
            .with_llm_and_middleware(Arc::new(Mutex::new(mock)), middleware_hooks.clone())
            .build();

        assert!(ai.llm().is_some());
        assert!(ai.llm().unwrap().middleware_hooks().is_some());

        let llm_middleware = ai.llm().unwrap().middleware_hooks().unwrap();
        assert!(Arc::ptr_eq(&llm_middleware, &middleware_hooks));
    }

    #[test]
    fn test_builder_llm_without_extensions_has_no_middleware() {
        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![]));
        let ai = DriftScriptAi::builder()
            .with_llm(Arc::new(Mutex::new(mock)))
            .build();

        assert!(ai.llm().is_some());
        assert!(ai.llm().unwrap().middleware_hooks().is_none());
    }

    #[tokio::test]
    async fn test_builder_middleware_hooks_work_together() {
        use crate::extensions::MiddlewareHook;
        use drift_script::value::NativeFn;
        use drift_provider::GenerateResponse;

        let response = GenerateResponse {
            text: "Original".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        };
        let mock: Box<dyn TextGenerator> = Box::new(MockProvider::new(vec![response]));

        let post: NativeFn = Arc::new(|args| {
            Box::pin(async move {
                if let DriftValue::Object(ctx) = &args[0] {
                    let mut modified = ctx.clone();
                    modified.insert(
                        "response".to_string(),
                        DriftValue::String(Arc::new("[Middleware] Original".to_string())),
                    );
                    return DriftValue::Object(modified);
                }
                args[0].clone()
            })
        });

        let ai = DriftScriptAi::builder()
            .with_llm(Arc::new(Mutex::new(mock)))
            .with_extensions()
            .build();

        if let Some(extensions) = ai.extensions() {
            let hooks = extensions.middleware_hooks();
            let mut guard = hooks.lock().await;
            guard.push(MiddlewareHook {
                pre_request: None,
                post_response: Some(post),
            });
        }

        let env = Arc::new(Environment::new());
        ai.inject_all(&env);

        let chat_fn = env.get("llm").and_then(|v| match v {
            DriftValue::Object(obj) => obj.get("chat").cloned(),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = chat_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("Hi".to_string()))]).await;
            match result {
                DriftValue::Object(obj) => {
                    if let DriftValue::String(text) = obj.get("text").unwrap() {
                        assert_eq!(text.as_ref(), "[Middleware] Original");
                    }
                }
                _ => panic!("Expected Object result"),
            }
        }
    }
}
