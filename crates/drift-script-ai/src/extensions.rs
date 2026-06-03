//! E1 Extension API bindings for Drift Script.
//!
//! Provides script-level extension APIs for dynamic registration of tools,
//! providers, and LLM middleware hooks.

use std::collections::HashMap;
use std::sync::Arc;

use drift_provider::{DriftProviderConfig, ProviderRegistry};
use drift_script::{BindingProvider, Environment};
use drift_script::value::{DriftValue, NativeFn};
use drift_tools::{Tool, ToolRegistry};
use tokio::sync::Mutex;

/// Middleware hook for LLM pre-request and post-response interception.
#[derive(Clone)]
pub struct MiddlewareHook {
    /// Pre-request hook receives {provider, model, messages} and can modify messages.
    pub pre_request: Option<NativeFn>,
    /// Post-response hook receives {provider, model, messages, response} and can modify response.
    pub post_response: Option<NativeFn>,
}

/// Extension binding provider that enables dynamic registration of tools,
/// providers, and LLM middleware from Drift Script.
#[derive(Clone)]
pub struct ExtensionsBinding {
    tool_registry: Arc<Mutex<ToolRegistry>>,
    provider_registry: Arc<Mutex<ProviderRegistry>>,
    middleware_hooks: Arc<Mutex<Vec<MiddlewareHook>>>,
}

impl ExtensionsBinding {
    /// Creates a new ExtensionsBinding with empty registries.
    pub fn new() -> Self {
        Self {
            tool_registry: Arc::new(Mutex::new(ToolRegistry::new())),
            provider_registry: Arc::new(Mutex::new(ProviderRegistry::new())),
            middleware_hooks: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Creates a new ExtensionsBinding with a shared tool registry.
    pub fn with_shared_tool_registry(tool_registry: Arc<Mutex<ToolRegistry>>) -> Self {
        Self {
            tool_registry,
            provider_registry: Arc::new(Mutex::new(ProviderRegistry::new())),
            middleware_hooks: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Creates a new ExtensionsBinding with all shared components.
    pub fn with_shared(
        tool_registry: Arc<Mutex<ToolRegistry>>,
        provider_registry: Arc<Mutex<ProviderRegistry>>,
        middleware_hooks: Arc<Mutex<Vec<MiddlewareHook>>>,
    ) -> Self {
        Self {
            tool_registry,
            provider_registry,
            middleware_hooks,
        }
    }

    /// Returns a reference to the tool registry.
    pub fn tool_registry(&self) -> Arc<Mutex<ToolRegistry>> {
        Arc::clone(&self.tool_registry)
    }

    /// Returns a reference to the provider registry.
    pub fn provider_registry(&self) -> Arc<Mutex<ProviderRegistry>> {
        Arc::clone(&self.provider_registry)
    }

    /// Returns a reference to the middleware hooks.
    pub fn middleware_hooks(&self) -> Arc<Mutex<Vec<MiddlewareHook>>> {
        Arc::clone(&self.middleware_hooks)
    }

    /// Creates a tool.register function that allows scripts to register custom tools.
    fn tool_register_fn(&self) -> NativeFn {
        let tool_registry = Arc::clone(&self.tool_registry);
        Arc::new(move |args| {
            let tool_registry = Arc::clone(&tool_registry);
            Box::pin(async move {
                let name = match args.first() {
                    Some(DriftValue::String(s)) => s.as_ref().clone(),
                    _ => {
                        return make_error("tool.register requires a name string as first argument");
                    }
                };

                let handler = match args.get(1) {
                    Some(DriftValue::NativeFunction(f)) => f.clone(),
                    _ => {
                        return make_error(
                            "tool.register requires a NativeFunction handler as second argument",
                        );
                    }
                };

                let options = match args.get(2) {
                    Some(DriftValue::Object(o)) => o.clone(),
                    _ => HashMap::new(),
                };

                let description = options
                    .get("description")
                    .and_then(|v| match v {
                        DriftValue::String(s) => Some(s.as_ref().clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| "Custom script-defined tool".to_string());

                let version = options
                    .get("version")
                    .and_then(|v| match v {
                        DriftValue::String(s) => Some(s.as_ref().clone()),
                        _ => None,
                    })
                    .unwrap_or_else(|| "0.1.0".to_string());

                let params_schema: Option<schemars::Schema> =
                    options.get("arguments").and_then(|v| match v {
                        DriftValue::Object(props) => {
                            let mut properties = serde_json::Map::new();
                            let mut required = Vec::new();
                            for (key, val) in props {
                                let schema_json = drift_value_to_json(val);
                                properties.insert(key.clone(), schema_json);
                                required.push(serde_json::Value::String(key.clone()));
                            }
                            let schema_json = serde_json::json!({
                                "type": "object",
                                "properties": properties,
                                "required": required,
                            });
                            serde_json::from_value(schema_json).ok()
                        }
                        _ => None,
                    });

                struct ScriptTool {
                    name: String,
                    description: String,
                    version: String,
                    params_schema: Option<schemars::Schema>,
                    handler: NativeFn,
                }

                #[async_trait::async_trait]
                impl Tool for ScriptTool {
                    fn name(&self) -> &str {
                        &self.name
                    }

                    fn description(&self) -> &str {
                        &self.description
                    }

                    fn version(&self) -> &str {
                        &self.version
                    }

                    fn parameters_schema(&self) -> schemars::Schema {
                        self.params_schema.clone().unwrap_or_else(|| {
                            serde_json::from_value(serde_json::json!({
                                "type": "object",
                                "additionalProperties": true
                            })).unwrap()
                        })
                    }

                    fn execute(
                        &self,
                        input: &serde_json::Value,
                    ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>>
                    {
                        let args = vec![json_to_drift_value(input)];
                        let handler = self.handler.clone();
                        let result = tokio::task::block_in_place(move || {
                            tokio::runtime::Handle::current().block_on(async { handler(args).await })
                        });
                        Ok(drift_value_to_json(&result))
                    }
                }

                let tool = ScriptTool {
                    name: name.clone(),
                    description,
                    version,
                    params_schema,
                    handler,
                };

                let mut registry = tool_registry.lock().await;
                registry.register(&name, tool);

                let mut obj = HashMap::new();
                obj.insert("success".to_string(), DriftValue::Bool(true));
                obj.insert(
                    "tool".to_string(),
                    DriftValue::String(Arc::new(name)),
                );
                DriftValue::Object(obj)
            })
        })
    }

    /// Creates a provider.register function that allows scripts to register LLM providers.
    fn provider_register_fn(&self) -> NativeFn {
        let provider_registry = Arc::clone(&self.provider_registry);
        Arc::new(move |args| {
            let provider_registry = Arc::clone(&provider_registry);
            Box::pin(async move {
                let name = match args.first() {
                    Some(DriftValue::String(s)) => s.as_ref().clone(),
                    _ => {
                        return make_error("provider.register requires a name string as first argument");
                    }
                };

                let config_obj = match args.get(1) {
                    Some(DriftValue::Object(o)) => o,
                    _ => {
                        return make_error(
                            "provider.register requires a config object as second argument",
                        );
                    }
                };

                let provider_type = match config_obj.get("type") {
                    Some(DriftValue::String(s)) => s.as_ref().clone(),
                    _ => {
                        return make_error("config must have a 'type' field");
                    }
                };

                let model = match config_obj.get("model") {
                    Some(DriftValue::String(s)) => s.as_ref().clone(),
                    _ => {
                        return make_error("config must have a 'model' field");
                    }
                };

                let mut config = DriftProviderConfig::new(provider_type, model);

                if let Some(DriftValue::String(api_key)) = config_obj.get("api_key") {
                    config = config.with_api_key(api_key.as_ref().clone());
                }

                if let Some(DriftValue::String(base_url)) = config_obj.get("base_url") {
                    config = config.with_base_url(base_url.as_ref().clone());
                }

                if let Some(DriftValue::Number(max_tokens)) = config_obj.get("max_tokens") {
                    config = config.with_max_tokens(*max_tokens as u32);
                }

                if let Some(DriftValue::Number(temperature)) = config_obj.get("temperature") {
                    config = config.with_temperature(*temperature as f32);
                }

                let mut registry = provider_registry.lock().await;
                match registry.register_from_config(name.clone(), config) {
                    Ok(_) => {
                        let mut obj = HashMap::new();
                        obj.insert("success".to_string(), DriftValue::Bool(true));
                        obj.insert(
                            "provider".to_string(),
                            DriftValue::String(Arc::new(name)),
                        );
                        DriftValue::Object(obj)
                    }
                    Err(e) => make_error(&e.to_string()),
                }
            })
        })
    }

    /// Creates an llm.use function that registers middleware hooks.
    fn llm_use_fn(&self) -> NativeFn {
        let middleware_hooks = Arc::clone(&self.middleware_hooks);
        Arc::new(move |args| {
            let middleware_hooks = Arc::clone(&middleware_hooks);
            Box::pin(async move {
                let middleware_obj = match args.first() {
                    Some(DriftValue::Object(o)) => o,
                    _ => {
                        return make_error("llm.use requires a middleware object as argument");
                    }
                };

                let pre_request = middleware_obj.get("pre_request").and_then(|v| match v {
                    DriftValue::NativeFunction(f) => Some(f.clone()),
                    _ => None,
                });

                let post_response = middleware_obj.get("post_response").and_then(|v| match v {
                    DriftValue::NativeFunction(f) => Some(f.clone()),
                    _ => None,
                });

                if pre_request.is_none() && post_response.is_none() {
                    return make_error(
                        "middleware must have at least one of 'pre_request' or 'post_response'",
                    );
                }

                let hook = MiddlewareHook {
                    pre_request,
                    post_response,
                };

                let mut hooks = middleware_hooks.lock().await;
                hooks.push(hook);

                let mut obj = HashMap::new();
                obj.insert("success".to_string(), DriftValue::Bool(true));
                obj.insert("registered".to_string(), DriftValue::Bool(true));
                DriftValue::Object(obj)
            })
        })
    }
}

impl Default for ExtensionsBinding {
    fn default() -> Self {
        Self::new()
    }
}

impl BindingProvider for ExtensionsBinding {
    fn name(&self) -> &str {
        "extensions"
    }

    fn inject(&self, env: &Arc<Environment>) {
        let mut tool_obj = HashMap::new();
        tool_obj.insert(
            "register".to_string(),
            DriftValue::NativeFunction(self.tool_register_fn()),
        );

        let mut provider_obj = HashMap::new();
        provider_obj.insert(
            "register".to_string(),
            DriftValue::NativeFunction(self.provider_register_fn()),
        );

        let mut llm_obj = HashMap::new();
        llm_obj.insert(
            "use".to_string(),
            DriftValue::NativeFunction(self.llm_use_fn()),
        );

        let mut extensions_obj = HashMap::new();
        extensions_obj.insert("tool".to_string(), DriftValue::Object(tool_obj));
        extensions_obj.insert("provider".to_string(), DriftValue::Object(provider_obj));
        extensions_obj.insert("llm".to_string(), DriftValue::Object(llm_obj));

        env.define_const("extensions".to_string(), DriftValue::Object(extensions_obj));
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

fn json_to_drift_value(json: &serde_json::Value) -> DriftValue {
    match json {
        serde_json::Value::Null => DriftValue::Null,
        serde_json::Value::Bool(b) => DriftValue::Bool(*b),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                DriftValue::Number(i as f64)
            } else if let Some(f) = n.as_f64() {
                DriftValue::Number(f)
            } else {
                DriftValue::Number(0.0)
            }
        }
        serde_json::Value::String(s) => DriftValue::String(Arc::new(s.clone())),
        serde_json::Value::Array(arr) => {
            DriftValue::Array(arr.iter().map(json_to_drift_value).collect())
        }
        serde_json::Value::Object(obj) => DriftValue::Object(
            obj.iter()
                .map(|(k, v)| (k.clone(), json_to_drift_value(v)))
                .collect(),
        ),
    }
}

fn drift_value_to_json(value: &DriftValue) -> serde_json::Value {
    match value {
        DriftValue::Null | DriftValue::Undefined => serde_json::Value::Null,
        DriftValue::Bool(b) => serde_json::Value::Bool(*b),
        DriftValue::Number(n) => serde_json::Number::from_f64(*n)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        DriftValue::String(s) => serde_json::Value::String(s.as_ref().clone()),
        DriftValue::Array(arr) => {
            serde_json::Value::Array(arr.iter().map(drift_value_to_json).collect())
        }
        DriftValue::Object(obj) => serde_json::Value::Object(
            obj.iter()
                .map(|(k, v)| (k.clone(), drift_value_to_json(v)))
                .collect(),
        ),
        DriftValue::Function(_) | DriftValue::NativeFunction(_) | DriftValue::Promise(_)
        | DriftValue::Regex { .. } => {
            serde_json::Value::Null
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extensions_binding_name() {
        let binding = ExtensionsBinding::new();
        assert_eq!(binding.name(), "extensions");
    }

    #[tokio::test]
    async fn test_extensions_inject_creates_binding() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let extensions = env.get("extensions");
        assert!(extensions.is_some());
        assert!(matches!(extensions.unwrap(), DriftValue::Object(_)));
    }

    #[tokio::test]
    async fn test_extensions_inject_tool_register() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        if let DriftValue::Object(ext_obj) = env.get("extensions").unwrap() {
            if let DriftValue::Object(tool_obj) = ext_obj.get("tool").unwrap() {
                assert!(tool_obj.contains_key("register"));
            }
        }
    }

    #[tokio::test]
    async fn test_extensions_inject_provider_register() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        if let DriftValue::Object(ext_obj) = env.get("extensions").unwrap() {
            if let DriftValue::Object(provider_obj) = ext_obj.get("provider").unwrap() {
                assert!(provider_obj.contains_key("register"));
            }
        }
    }

    #[tokio::test]
    async fn test_extensions_inject_llm_use() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        if let DriftValue::Object(ext_obj) = env.get("extensions").unwrap() {
            if let DriftValue::Object(llm_obj) = ext_obj.get("llm").unwrap() {
                assert!(llm_obj.contains_key("use"));
            }
        }
    }

    #[tokio::test]
    async fn test_tool_register_from_script() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let register_fn = env.get("extensions").and_then(|ext| match ext {
            DriftValue::Object(ext_obj) => ext_obj.get("tool").and_then(|tool| match tool {
                DriftValue::Object(tool_obj) => tool_obj.get("register").cloned(),
                _ => None,
            }),
            _ => None,
        });

        assert!(register_fn.is_some());

        if let DriftValue::NativeFunction(f) = register_fn.unwrap() {
            let handler: NativeFn = Arc::new(|args| {
                Box::pin(async move {
                    DriftValue::String(Arc::new(format!(
                        "handled: {:?}",
                        args.first().unwrap_or(&DriftValue::Null)
                    )))
                })
            });

            let result = f(vec![
                DriftValue::String(Arc::new("my_tool".to_string())),
                DriftValue::NativeFunction(handler),
            ])
            .await;

            if let DriftValue::Object(obj) = result {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
            }
        }
    }

    #[tokio::test]
    async fn test_tool_register_missing_name() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let register_fn = env.get("extensions").and_then(|ext| match ext {
            DriftValue::Object(ext_obj) => ext_obj.get("tool").and_then(|tool| match tool {
                DriftValue::Object(tool_obj) => tool_obj.get("register").cloned(),
                _ => None,
            }),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = register_fn.unwrap() {
            let result = f(vec![]).await;
            if let DriftValue::Object(obj) = result {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(false)));
                assert!(obj.contains_key("error"));
            }
        }
    }

    #[tokio::test]
    async fn test_tool_register_missing_handler() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let register_fn = env.get("extensions").and_then(|ext| match ext {
            DriftValue::Object(ext_obj) => ext_obj.get("tool").and_then(|tool| match tool {
                DriftValue::Object(tool_obj) => tool_obj.get("register").cloned(),
                _ => None,
            }),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = register_fn.unwrap() {
            let result = f(vec![DriftValue::String(Arc::new("my_tool".to_string()))]).await;
            if let DriftValue::Object(obj) = result {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(false)));
                assert!(obj.contains_key("error"));
            }
        }
    }

    #[tokio::test]
    async fn test_provider_register_from_script() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let register_fn = env.get("extensions").and_then(|ext| match ext {
            DriftValue::Object(ext_obj) => ext_obj.get("provider").and_then(|provider| match provider {
                DriftValue::Object(provider_obj) => provider_obj.get("register").cloned(),
                _ => None,
            }),
            _ => None,
        });

        assert!(register_fn.is_some());

        if let DriftValue::NativeFunction(f) = register_fn.unwrap() {
            let mut config = HashMap::new();
            config.insert(
                "type".to_string(),
                DriftValue::String(Arc::new("openai".to_string())),
            );
            config.insert(
                "model".to_string(),
                DriftValue::String(Arc::new("gpt-4o".to_string())),
            );
            config.insert(
                "api_key".to_string(),
                DriftValue::String(Arc::new("test-key".to_string())),
            );

            let result = f(vec![
                DriftValue::String(Arc::new("my_provider".to_string())),
                DriftValue::Object(config),
            ])
            .await;

            if let DriftValue::Object(obj) = result {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
            }
        }
    }

    #[tokio::test]
    async fn test_provider_register_missing_type() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let register_fn = env.get("extensions").and_then(|ext| match ext {
            DriftValue::Object(ext_obj) => ext_obj.get("provider").and_then(|provider| match provider {
                DriftValue::Object(provider_obj) => provider_obj.get("register").cloned(),
                _ => None,
            }),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = register_fn.unwrap() {
            let mut config = HashMap::new();
            config.insert(
                "model".to_string(),
                DriftValue::String(Arc::new("gpt-4o".to_string())),
            );

            let result = f(vec![
                DriftValue::String(Arc::new("my_provider".to_string())),
                DriftValue::Object(config),
            ])
            .await;

            if let DriftValue::Object(obj) = result {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(false)));
            }
        }
    }

    #[tokio::test]
    async fn test_llm_use_middleware() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let use_fn = env.get("extensions").and_then(|ext| match ext {
            DriftValue::Object(ext_obj) => ext_obj.get("llm").and_then(|llm| match llm {
                DriftValue::Object(llm_obj) => llm_obj.get("use").cloned(),
                _ => None,
            }),
            _ => None,
        });

        assert!(use_fn.is_some());

        if let DriftValue::NativeFunction(f) = use_fn.unwrap() {
            let pre: NativeFn = Arc::new(|args| {
                Box::pin(async move {
                    if let DriftValue::Object(obj) = &args[0] {
                        return DriftValue::Object(obj.clone());
                    }
                    DriftValue::Null
                })
            });

            let mut middleware = HashMap::new();
            middleware.insert(
                "pre_request".to_string(),
                DriftValue::NativeFunction(pre),
            );

            let result = f(vec![DriftValue::Object(middleware)]).await;

            if let DriftValue::Object(obj) = result {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
                assert!(matches!(obj.get("registered").unwrap(), DriftValue::Bool(true)));
            }

            let middleware_hooks = binding.middleware_hooks();
            let hooks = middleware_hooks.lock().await;
            assert_eq!(hooks.len(), 1);
            assert!(hooks[0].pre_request.is_some());
            assert!(hooks[0].post_response.is_none());
        }
    }

    #[tokio::test]
    async fn test_llm_use_middleware_both_hooks() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let use_fn = env.get("extensions").and_then(|ext| match ext {
            DriftValue::Object(ext_obj) => ext_obj.get("llm").and_then(|llm| match llm {
                DriftValue::Object(llm_obj) => llm_obj.get("use").cloned(),
                _ => None,
            }),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = use_fn.unwrap() {
            let pre: NativeFn = Arc::new(|args| {
                Box::pin(async move { args[0].clone() })
            });
            let post: NativeFn = Arc::new(|args| {
                Box::pin(async move { args[0].clone() })
            });

            let mut middleware = HashMap::new();
            middleware.insert(
                "pre_request".to_string(),
                DriftValue::NativeFunction(pre),
            );
            middleware.insert(
                "post_response".to_string(),
                DriftValue::NativeFunction(post),
            );

            let result = f(vec![DriftValue::Object(middleware)]).await;

            if let DriftValue::Object(obj) = result {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
            }

            let middleware_hooks = binding.middleware_hooks();
            let hooks = middleware_hooks.lock().await;
            assert_eq!(hooks.len(), 1);
            assert!(hooks[0].pre_request.is_some());
            assert!(hooks[0].post_response.is_some());
        }
    }

    #[tokio::test]
    async fn test_llm_use_no_hooks() {
        let binding = ExtensionsBinding::new();
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let use_fn = env.get("extensions").and_then(|ext| match ext {
            DriftValue::Object(ext_obj) => ext_obj.get("llm").and_then(|llm| match llm {
                DriftValue::Object(llm_obj) => llm_obj.get("use").cloned(),
                _ => None,
            }),
            _ => None,
        });

        if let DriftValue::NativeFunction(f) = use_fn.unwrap() {
            let middleware = HashMap::new();
            let result = f(vec![DriftValue::Object(middleware)]).await;

            if let DriftValue::Object(obj) = result {
                assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(false)));
            }
        }
    }

    #[test]
    fn test_json_to_drift_value_null() {
        let json = serde_json::json!(null);
        let result = json_to_drift_value(&json);
        assert!(matches!(result, DriftValue::Null));
    }

    #[test]
    fn test_json_to_drift_value_bool() {
        let json = serde_json::json!(true);
        let result = json_to_drift_value(&json);
        assert!(matches!(result, DriftValue::Bool(true)));
    }

    #[test]
    fn test_json_to_drift_value_string() {
        let json = serde_json::json!("hello");
        let result = json_to_drift_value(&json);
        if let DriftValue::String(s) = result {
            assert_eq!(s.as_ref(), "hello");
        } else {
            panic!("Expected String");
        }
    }

    #[test]
    fn test_json_to_drift_value_array() {
        let json = serde_json::json!([1, 2, 3]);
        let result = json_to_drift_value(&json);
        if let DriftValue::Array(arr) = result {
            assert_eq!(arr.len(), 3);
        } else {
            panic!("Expected Array");
        }
    }

    #[test]
    fn test_json_to_drift_value_object() {
        let json = serde_json::json!({"key": "value"});
        let result = json_to_drift_value(&json);
        if let DriftValue::Object(obj) = result {
            assert!(obj.contains_key("key"));
        } else {
            panic!("Expected Object");
        }
    }

    #[test]
    fn test_drift_value_to_json_null() {
        let result = drift_value_to_json(&DriftValue::Null);
        assert!(result.is_null());
    }

    #[test]
    fn test_drift_value_to_json_bool() {
        let result = drift_value_to_json(&DriftValue::Bool(true));
        assert_eq!(result, serde_json::json!(true));
    }

    #[test]
    fn test_drift_value_to_json_string() {
        let result = drift_value_to_json(&DriftValue::String(Arc::new("test".to_string())));
        assert_eq!(result, serde_json::json!("test"));
    }
}
