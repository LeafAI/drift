//! Local tool invocation — `tools.call()` and `tools.list()`.
//!
//! Covers tools registered in the `ToolRegistry` (built-in and custom).
//! MCP tools remain under `mcp.call()` / `mcp.tools()`.

use std::collections::HashMap;
use std::sync::Arc;

use drift_script::value::{DriftValue, NativeFn};
use drift_script::{BindingProvider, Environment};
use drift_tools::ToolRegistry;
#[cfg(test)]
use drift_tools::Tool;
use tokio::sync::Mutex;

use crate::mcp::{drift_value_to_json, extract_string, json_to_drift_value};

#[derive(Clone, Default)]
pub struct ToolsBinding {
    registry: Option<Arc<Mutex<ToolRegistry>>>,
}

impl ToolsBinding {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_registry(registry: Arc<Mutex<ToolRegistry>>) -> Self {
        Self {
            registry: Some(registry),
        }
    }

    fn call_fn(&self) -> NativeFn {
        let registry = self.registry.clone();

        Arc::new(move |args| {
            let registry = registry.clone();
            Box::pin(async move {
                let name = args.first().and_then(extract_string).unwrap_or_default();
                if name.is_empty() {
                    return make_error("tools.call: tool name is required");
                }

                let arguments_json = match args.get(1) {
                    Some(v) => drift_value_to_json(v),
                    None => serde_json::json!({}),
                };

                let registry = match &registry {
                    Some(r) => r,
                    None => return make_error("tools.call: no tool registry configured"),
                };
                let guard = registry.lock().await;
                let tool = match guard.get(&name) {
                    Some(t) => t,
                    None => {
                        return make_error(&format!(
                            "tools.call: tool '{}' not found",
                            name
                        ))
                    }
                };
                match tool.execute(&arguments_json) {
                    Ok(result) => make_success(result),
                    Err(e) => make_error(&e.to_string()),
                }
            })
        })
    }

    fn list_fn(&self) -> NativeFn {
        let registry = self.registry.clone();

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
                                serde_json::to_value(&schema)
                                    .unwrap_or(serde_json::json!({}));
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
                                json_to_drift_value(&schema_json),
                            );
                            Some(DriftValue::Object(obj))
                        })
                        .collect();
                    DriftValue::Array(tools)
                } else {
                    let names: Vec<DriftValue> = guard
                        .list()
                        .into_iter()
                        .map(|n| DriftValue::String(Arc::new(n)))
                        .collect();
                    DriftValue::Array(names)
                }
            })
        })
    }
}

impl BindingProvider for ToolsBinding {
    fn name(&self) -> &str {
        "tools"
    }

    fn inject(&self, env: &Arc<Environment>) {
        let mut obj = HashMap::new();
        obj.insert(
            "call".to_string(),
            DriftValue::NativeFunction(self.call_fn()),
        );
        obj.insert(
            "list".to_string(),
            DriftValue::NativeFunction(self.list_fn()),
        );
        env.define_const("tools".to_string(), DriftValue::Object(obj));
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

fn make_success(result: serde_json::Value) -> DriftValue {
    let mut obj = HashMap::new();
    obj.insert("success".to_string(), DriftValue::Bool(true));
    obj.insert("result".to_string(), json_to_drift_value(&result));
    DriftValue::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn call(f: NativeFn, args: Vec<DriftValue>) -> DriftValue {
        f(args).await
    }

    fn get_call_fn(env: &Environment) -> NativeFn {
        match env.get("tools").unwrap() {
            DriftValue::Object(ref o) => match o.get("call").unwrap() {
                DriftValue::NativeFunction(f) => f.clone(),
                _ => panic!("expected native fn"),
            },
            _ => panic!("expected object"),
        }
    }

    fn get_list_fn(env: &Environment) -> NativeFn {
        match env.get("tools").unwrap() {
            DriftValue::Object(ref o) => match o.get("list").unwrap() {
                DriftValue::NativeFunction(f) => f.clone(),
                _ => panic!("expected native fn"),
            },
            _ => panic!("expected object"),
        }
    }

    // ── Stub tools ─────────────────────────────────────────────────

    struct EchoTool {
        name: String,
    }

    impl Tool for EchoTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "Echoes input"
        }
        fn execute(
            &self,
            input: &serde_json::Value,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            Ok(input.clone())
        }
    }

    struct AddTool {
        name: String,
    }

    impl Tool for AddTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "Adds numbers"
        }
        fn execute(
            &self,
            _input: &serde_json::Value,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error + Send + Sync>> {
            Ok(serde_json::json!(42))
        }
    }

    // ── Tests ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_tools_call_local() {
        let mut registry = ToolRegistry::new();
        registry.register("echo", EchoTool { name: "echo".into() });

        let binding = ToolsBinding::with_registry(Arc::new(Mutex::new(registry)));
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let result = call(
            get_call_fn(&env),
            vec![
                DriftValue::String(Arc::new("echo".to_string())),
                DriftValue::String(Arc::new("hello".to_string())),
            ],
        )
        .await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success"), Some(DriftValue::Bool(true))));
                let r = obj.get("result").unwrap();
                assert!(matches!(r, DriftValue::String(s) if s.as_str() == "hello"));
            }
            _ => panic!("expected object, got {:?}", result),
        }
    }

    #[tokio::test]
    async fn test_tools_call_not_found() {
        let registry = ToolRegistry::new();
        let binding = ToolsBinding::with_registry(Arc::new(Mutex::new(registry)));
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let result = call(
            get_call_fn(&env),
            vec![DriftValue::String(Arc::new("nonexistent".to_string()))],
        )
        .await;

        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success"), Some(DriftValue::Bool(false))));
                let err = obj
                    .get("error")
                    .and_then(|v| match v {
                        DriftValue::String(s) => Some(s.as_str()),
                        _ => None,
                    })
                    .unwrap();
                assert!(err.contains("not found"));
            }
            _ => panic!("expected error object"),
        }
    }

    #[tokio::test]
    async fn test_tools_call_missing_name() {
        let registry = ToolRegistry::new();
        let binding = ToolsBinding::with_registry(Arc::new(Mutex::new(registry)));
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let result = call(get_call_fn(&env), vec![]).await;
        match result {
            DriftValue::Object(obj) => {
                assert!(matches!(obj.get("success"), Some(DriftValue::Bool(false))));
            }
            _ => panic!("expected error object"),
        }
    }

    #[tokio::test]
    async fn test_tools_list() {
        let mut registry = ToolRegistry::new();
        registry.register("echo", EchoTool { name: "echo".into() });
        registry.register("add", AddTool { name: "add".into() });

        let binding = ToolsBinding::with_registry(Arc::new(Mutex::new(registry)));
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let result = call(get_list_fn(&env), vec![]).await;
        match result {
            DriftValue::Array(arr) => {
                let names: Vec<&str> = arr
                    .iter()
                    .filter_map(|v| match v {
                        DriftValue::String(s) => Some(s.as_str()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(names.len(), 2);
                assert!(names.contains(&"echo"));
                assert!(names.contains(&"add"));
            }
            _ => panic!("expected array"),
        }
    }

    #[tokio::test]
    async fn test_tools_list_detailed() {
        let mut registry = ToolRegistry::new();
        registry.register("echo", EchoTool { name: "echo".into() });

        let binding = ToolsBinding::with_registry(Arc::new(Mutex::new(registry)));
        let env = Arc::new(Environment::new());
        binding.inject(&env);

        let result = call(get_list_fn(&env), vec![DriftValue::Bool(true)]).await;
        match result {
            DriftValue::Array(arr) => {
                assert_eq!(arr.len(), 1);
                if let DriftValue::Object(obj) = &arr[0] {
                    assert!(obj.contains_key("name"));
                    assert!(obj.contains_key("description"));
                    assert!(obj.contains_key("inputSchema"));
                }
            }
            _ => panic!("expected array"),
        }
    }
}
