//! Integration tests for AI primitive bindings.
//!
//! These tests verify end-to-end integration of LLM, MCP, Workflow, and Middleware
//! bindings within the Drift Script interpreter, using mock providers and tools.

use std::collections::HashMap;
use std::sync::Arc;

use drift_provider::{GenerateResponse, MockProvider, TextGenerator};
use drift_script::{DriftValue, Interpreter, ScriptParser};
use drift_script::value::NativeFn;
use drift_script_ai::{DriftScriptAi, LlmBinding, McpBinding, MiddlewareHook};
use tokio::sync::Mutex;

type InterpretResult = Result<DriftValue, drift_script::RuntimeError>;

async fn run_script_with_ai(source: &str, ai: &DriftScriptAi) -> InterpretResult {
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    ai.inject_all(&interp.env());
    interp.evaluate(&stmts).await
}

async fn run_script_with_ai_and_stdlib(
    source: &str,
    ai: &DriftScriptAi,
) -> InterpretResult {
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let registry = drift_script_stdlib::BindingRegistry::new();
    registry.register_to(&interp);
    ai.inject_all(&interp.env());
    interp.evaluate(&stmts).await
}

fn get_string_field(value: &DriftValue, field: &str) -> Option<String> {
    match value {
        DriftValue::Object(obj) => match obj.get(field) {
            Some(DriftValue::String(s)) => Some(s.as_ref().clone()),
            _ => None,
        },
        _ => None,
    }
}

fn get_bool_field(value: &DriftValue, field: &str) -> Option<bool> {
    match value {
        DriftValue::Object(obj) => match obj.get(field) {
            Some(DriftValue::Bool(b)) => Some(*b),
            _ => None,
        },
        _ => None,
    }
}

fn get_number_field(value: &DriftValue, field: &str) -> Option<f64> {
    match value {
        DriftValue::Object(obj) => match obj.get(field) {
            Some(DriftValue::Number(n)) => Some(*n),
            _ => None,
        },
        _ => None,
    }
}

fn get_array_field(value: &DriftValue, field: &str) -> Option<Vec<DriftValue>> {
    match value {
        DriftValue::Object(obj) => match obj.get(field) {
            Some(DriftValue::Array(arr)) => Some(arr.clone()),
            _ => None,
        },
        _ => None,
    }
}

// ============================================================================
// Category 1: LLM Integration Tests
// ============================================================================

#[tokio::test]
async fn test_llm_chat_basic_mock_response() {
    let mock_response = GenerateResponse {
        text: "Hello from mock LLM!".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let llm_binding = LlmBinding::with_mock(vec![mock_response]);

    let ai = DriftScriptAi::builder().with_llm(llm_binding.provider()).build();

    let source = r#"
        const result = await llm.chat("Hello");
        result;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    assert_eq!(
        get_string_field(&result, "text").unwrap(),
        "Hello from mock LLM!"
    );
    assert!(get_bool_field(&result, "finished").unwrap());
}

#[tokio::test]
async fn test_llm_chat_returns_object_with_text_field() {
    let mock_response = GenerateResponse {
        text: "Response text here".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let llm_binding = LlmBinding::with_mock(vec![mock_response]);

    let ai = DriftScriptAi::builder().with_llm(llm_binding.provider()).build();

    let source = r#"
        const response = await llm.chat("Hello");
        const hasText = typeof response.text === 'string';
        const hasFinished = typeof response.finished === 'boolean';
        ({ hasText, hasFinished, text: response.text })
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::Object(ref obj) => {
            assert!(matches!(obj.get("hasText").unwrap(), DriftValue::Bool(true)));
            assert!(matches!(obj.get("hasFinished").unwrap(), DriftValue::Bool(true)));
            assert_eq!(
                get_string_field(&result, "text").unwrap(),
                "Response text here"
            );
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_llm_chat_multiple_turns() {
    let responses = vec![
        GenerateResponse {
            text: "Hi there!".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "I'm doing great, thanks for asking!".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
        GenerateResponse {
            text: "The weather is sunny today.".to_string(),
            tool_calls: vec![],
            is_finished: true,
            ..Default::default()
        },
    ];
    let llm_binding = LlmBinding::with_mock(responses);

    let ai = DriftScriptAi::builder().with_llm(llm_binding.provider()).build();

    let source = r#"
        const r1 = await llm.chat("Hello");
        const r2 = await llm.chat("How are you?");
        const r3 = await llm.chat("What's the weather like?");
        [r1.text, r2.text, r3.text];
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::Array(arr) => {
            assert_eq!(arr.len(), 3);
            match &arr[0] {
                DriftValue::String(s) => assert_eq!(s.as_ref(), "Hi there!"),
                _ => panic!("Expected string"),
            }
            match &arr[1] {
                DriftValue::String(s) => assert_eq!(s.as_ref(), "I'm doing great, thanks for asking!"),
                _ => panic!("Expected string"),
            }
            match &arr[2] {
                DriftValue::String(s) => assert_eq!(s.as_ref(), "The weather is sunny today."),
                _ => panic!("Expected string"),
            }
        }
        _ => panic!("Expected Array result"),
    }
}

#[tokio::test]
async fn test_llm_chat_with_messages_array() {
    let mock_response = GenerateResponse {
        text: "Multi-message response".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let llm_binding = LlmBinding::with_mock(vec![mock_response]);

    let ai = DriftScriptAi::builder().with_llm(llm_binding.provider()).build();

    let source = r#"
        const messages = [
            { role: "system", content: "You are a helpful assistant." },
            { role: "user", content: "Hello!" }
        ];
        const result = await llm.chat(messages);
        result.text;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::String(s) => assert_eq!(s.as_ref(), "Multi-message response"),
        _ => panic!("Expected String result"),
    }
}

#[tokio::test]
async fn test_llm_stream_returns_chunks_and_text() {
    let mock_response = GenerateResponse {
        text: "Streaming response text".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let llm_binding = LlmBinding::with_mock(vec![mock_response]);

    let ai = DriftScriptAi::builder().with_llm(llm_binding.provider()).build();

    let source = r#"
        const result = await llm.stream("Tell me a story");
        const chunks = result.chunks;
        let chunkCount = 0;
        for (const _c of chunks) {
            chunkCount = chunkCount + 1;
        }
        const hasText = typeof result.text === 'string';
        const hasChunks = chunkCount > 0;
        ({ hasText, hasChunks, chunkCount, text: result.text })
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::Object(ref obj) => {
            assert!(matches!(obj.get("hasText").unwrap(), DriftValue::Bool(true)));
            assert!(matches!(obj.get("hasChunks").unwrap(), DriftValue::Bool(true)));
            let chunk_count = get_number_field(&result, "chunkCount").unwrap();
            assert!(chunk_count > 0.0);
            assert_eq!(
                get_string_field(&result, "text").unwrap(),
                "Streaming response text"
            );
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_llm_stream_chunks_have_delta() {
    let mock_response = GenerateResponse {
        text: "Hello".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let llm_binding = LlmBinding::with_mock(vec![mock_response]);

    let ai = DriftScriptAi::builder().with_llm(llm_binding.provider()).build();

    let source = r#"
        const result = await llm.stream("Hi");
        const chunks = result.chunks;
        let allHaveDelta = true;
        let combined = '';
        for (const c of chunks) {
            if (typeof c.delta !== 'string') {
                allHaveDelta = false;
            }
            combined = combined + c.delta;
        }
        ({ allHaveDelta, combined, expected: result.text })
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::Object(ref obj) => {
            assert!(matches!(obj.get("allHaveDelta").unwrap(), DriftValue::Bool(true)));
            assert_eq!(
                get_string_field(&result, "combined").unwrap(),
                get_string_field(&result, "expected").unwrap()
            );
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_llm_exhausts_mock_responses() {
    let llm_binding = LlmBinding::with_mock(vec![GenerateResponse {
        text: "Only response".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    }]);

    let ai = DriftScriptAi::builder().with_llm(llm_binding.provider()).build();

    let source = r#"
        const r1 = await llm.chat("First");
        const r2 = await llm.chat("Second - should error");
        r2;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    assert!(matches!(
        get_bool_field(&result, "success"),
        Some(false)
    ));
    assert!(get_string_field(&result, "error").is_some());
}

#[tokio::test]
async fn test_llm_chat_with_tool_calls_response() {
    let tool_call = drift_provider::ToolCall {
        name: "get_weather".to_string(),
        arguments: serde_json::json!({ "city": "San Francisco" }),
        id: Some("call-123".to_string()),
    };
    let mock_response = GenerateResponse {
        text: "Let me check the weather for you.".to_string(),
        tool_calls: vec![tool_call],
        is_finished: false,
        ..Default::default()
    };
    let llm_binding = LlmBinding::with_mock(vec![mock_response]);

    let ai = DriftScriptAi::builder().with_llm(llm_binding.provider()).build();

    let source = r#"
        const result = await llm.chat("What's the weather in SF?");
        const toolCalls = result.tool_calls;
        let tcLen = 0;
        for (const _tc of toolCalls) {
            tcLen = tcLen + 1;
        }
        const hasToolCalls = tcLen > 0;
        let toolName = '';
        let first = true;
        for (const tc of toolCalls) {
            if (first) {
                toolName = tc.name;
                first = false;
            }
        }
        ({ text: result.text, hasToolCalls, toolName, finished: result.finished })
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::Object(ref obj) => {
            assert!(matches!(obj.get("hasToolCalls").unwrap(), DriftValue::Bool(true)));
            assert_eq!(
                get_string_field(&result, "text").unwrap(),
                "Let me check the weather for you."
            );
            assert_eq!(
                get_string_field(&result, "toolName").unwrap(),
                "get_weather"
            );
            assert!(matches!(obj.get("finished").unwrap(), DriftValue::Bool(false)));
        }
        _ => panic!("Expected Object result"),
    }
}

// ============================================================================
// Category 2: MCP Integration Tests
// ============================================================================

#[tokio::test]
async fn test_mcp_mock_tool_direct_call() {
    let get_weather: NativeFn = Arc::new(|args| {
        Box::pin(async move {
            let city = match args.first() {
                Some(DriftValue::Object(obj)) => match obj.get("city") {
                    Some(DriftValue::String(s)) => s.as_ref().clone(),
                    _ => "unknown".to_string(),
                },
                _ => "unknown".to_string(),
            };

            let mut result = HashMap::new();
            result.insert(
                "temperature".to_string(),
                DriftValue::Number(72.0),
            );
            result.insert(
                "condition".to_string(),
                DriftValue::String(Arc::new("sunny".to_string())),
            );
            result.insert(
                "city".to_string(),
                DriftValue::String(Arc::new(city)),
            );
            result.insert("success".to_string(), DriftValue::Bool(true));
            DriftValue::Object(result)
        })
    });

    let mcp_binding =
        McpBinding::with_mock_tools(vec![("get_weather".to_string(), get_weather)]);

    let ai = DriftScriptAi::builder().with_mcp_binding(mcp_binding).build();

    let source = r#"
        const result = await mcp.get_weather({ city: "New York" });
        result;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    assert!(get_bool_field(&result, "success").unwrap());
    assert_eq!(
        get_string_field(&result, "condition").unwrap(),
        "sunny"
    );
    assert_eq!(
        get_number_field(&result, "temperature").unwrap(),
        72.0
    );
    assert_eq!(get_string_field(&result, "city").unwrap(), "New York");
}

#[tokio::test]
async fn test_mcp_mock_tool_call_via_call_method() {
    let echo: NativeFn = Arc::new(|args| {
        Box::pin(async move {
            let input = match args.first() {
                Some(DriftValue::Object(obj)) => match obj.get("message") {
                    Some(DriftValue::String(s)) => s.as_ref().clone(),
                    _ => "no message".to_string(),
                },
                _ => "no message".to_string(),
            };

            let mut result = HashMap::new();
            result.insert(
                "echo".to_string(),
                DriftValue::String(Arc::new(input.clone())),
            );
            result.insert("success".to_string(), DriftValue::Bool(true));
            DriftValue::Object(result)
        })
    });

    let mcp_binding = McpBinding::with_mock_tools(vec![("echo".to_string(), echo)]);

    let ai = DriftScriptAi::builder().with_mcp_binding(mcp_binding).build();

    let source = r#"
        const result = await mcp.call("mock__echo", { message: "Hello MCP" });
        result;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    assert!(get_bool_field(&result, "success").unwrap());
    assert_eq!(
        get_string_field(&result, "echo").unwrap(),
        "Hello MCP"
    );
}

#[tokio::test]
async fn test_mcp_multiple_mock_tools() {
    let add: NativeFn = Arc::new(|args| {
        Box::pin(async move {
            let a = get_number_field(&args[0], "a").unwrap_or(0.0);
            let b = get_number_field(&args[0], "b").unwrap_or(0.0);

            let mut result = HashMap::new();
            result.insert("result".to_string(), DriftValue::Number(a + b));
            result.insert("success".to_string(), DriftValue::Bool(true));
            DriftValue::Object(result)
        })
    });

    let multiply: NativeFn = Arc::new(|args| {
        Box::pin(async move {
            let a = get_number_field(&args[0], "a").unwrap_or(0.0);
            let b = get_number_field(&args[0], "b").unwrap_or(0.0);

            let mut result = HashMap::new();
            result.insert("result".to_string(), DriftValue::Number(a * b));
            result.insert("success".to_string(), DriftValue::Bool(true));
            DriftValue::Object(result)
        })
    });

    let mcp_binding = McpBinding::with_mock_tools(vec![
        ("add".to_string(), add),
        ("multiply".to_string(), multiply),
    ]);

    let ai = DriftScriptAi::builder().with_mcp_binding(mcp_binding).build();

    let source = r#"
        const sum = await mcp.add({ a: 5, b: 3 });
        const product = await mcp.multiply({ a: 5, b: 3 });
        ({ sum: sum.result, product: product.result })
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    assert_eq!(get_number_field(&result, "sum").unwrap(), 8.0);
    assert_eq!(get_number_field(&result, "product").unwrap(), 15.0);
}

#[tokio::test]
async fn test_mcp_list_tools_includes_mock_tools() {
    let tool1: NativeFn = Arc::new(|_| Box::pin(async move { DriftValue::Null }));
    let tool2: NativeFn = Arc::new(|_| Box::pin(async move { DriftValue::Null }));

    let mcp_binding = McpBinding::with_mock_tools(vec![
        ("tool_one".to_string(), tool1),
        ("tool_two".to_string(), tool2),
    ]);

    let ai = DriftScriptAi::builder().with_mcp_binding(mcp_binding).build();

    let source = r#"
        const tools = await mcp.tools();
        tools;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::Array(arr) => {
            let tool_names: Vec<String> = arr
                .iter()
                .filter_map(|v| match v {
                    DriftValue::String(s) => Some(s.as_ref().clone()),
                    _ => None,
                })
                .collect();
            assert!(tool_names.contains(&"mock::tool_one".to_string()));
            assert!(tool_names.contains(&"mock::tool_two".to_string()));
        }
        _ => panic!("Expected Array result"),
    }
}

#[tokio::test]
async fn test_mcp_mock_tool_tracks_invocation() {
    let call_count = Arc::new(Mutex::new(0));
    let call_count_clone = call_count.clone();

    let counter: NativeFn = Arc::new(move |_| {
        let count = call_count_clone.clone();
        Box::pin(async move {
            let mut guard = count.lock().await;
            *guard += 1;
            let current = *guard;

            let mut result = HashMap::new();
            result.insert("callCount".to_string(), DriftValue::Number(current as f64));
            result.insert("success".to_string(), DriftValue::Bool(true));
            DriftValue::Object(result)
        })
    });

    let mcp_binding = McpBinding::with_mock_tools(vec![("counter".to_string(), counter)]);

    let ai = DriftScriptAi::builder().with_mcp_binding(mcp_binding).build();

    let source = r#"
        const r1 = await mcp.counter({});
        const r2 = await mcp.counter({});
        const r3 = await mcp.counter({});
        [r1.callCount, r2.callCount, r3.callCount];
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::Array(arr) => {
            match &arr[0] {
                DriftValue::Number(n) => assert_eq!(*n, 1.0),
                _ => panic!("Expected number"),
            }
            match &arr[1] {
                DriftValue::Number(n) => assert_eq!(*n, 2.0),
                _ => panic!("Expected number"),
            }
            match &arr[2] {
                DriftValue::Number(n) => assert_eq!(*n, 3.0),
                _ => panic!("Expected number"),
            }
        }
        _ => panic!("Expected Array result"),
    }

    assert_eq!(*call_count.lock().await, 3);
}

// ============================================================================
// Category 3: Workflow Integration Tests
// ============================================================================

#[tokio::test]
async fn test_workflow_define_and_run_simple() {
    let ai = DriftScriptAi::builder().with_workflow().build();

    let source = r#"
        await workflow.define("test-workflow", [
            {
                id: "init",
                type: "initialize",
                config: { goal: "Complete the test task" },
                transitions: [{ condition: "on_success", next: "end" }]
            }
        ]);

        const result = await workflow.run("test-workflow");
        result;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    assert!(get_bool_field(&result, "success").unwrap());
    assert!(get_string_field(&result, "text")
        .unwrap()
        .contains("initialized with goal"));
    assert!(get_number_field(&result, "iterations").unwrap() > 0.0);
}

#[tokio::test]
async fn test_workflow_multi_step_execution() {
    let ai = DriftScriptAi::builder().with_workflow().build();

    let source = r#"
        await workflow.define("multi-step", [
            {
                id: "step1",
                type: "initialize",
                config: { goal: "Start" },
                transitions: [{ condition: "on_success", next: "step2" }]
            },
            {
                id: "step2",
                type: "agent_turn",
                config: { prompt: "Process data" },
                transitions: [{ condition: "on_success", next: "step3" }]
            },
            {
                id: "step3",
                type: "evaluate",
                config: { goal_met: true },
                transitions: [{ condition: "on_success", next: "end" }]
            }
        ]);

        const result = await workflow.run("multi-step");
        ({
            success: result.success,
            iterations: result.iterations,
            finalText: result.text
        })
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::Object(ref obj) => {
            assert!(matches!(obj.get("success").unwrap(), DriftValue::Bool(true)));
            let iterations = get_number_field(&result, "iterations").unwrap();
            assert!(iterations >= 3.0);
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_workflow_run_with_input_data() {
    let ai = DriftScriptAi::builder().with_workflow().build();

    let source = r#"
        await workflow.define("input-workflow", [
            {
                id: "process",
                type: "agent_turn",
                config: { action: "handle" },
                transitions: [{ condition: "on_success", next: "end" }]
            }
        ]);

        const input = { userId: 123, task: "process_order" };
        const result = await workflow.run("input-workflow", input);
        result;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    assert!(get_bool_field(&result, "success").unwrap());
    let data = match &result {
        DriftValue::Object(obj) => obj.get("data").cloned(),
        _ => None,
    };
    assert!(data.is_some());
}

#[tokio::test]
async fn test_workflow_list_defined_workflows() {
    let ai = DriftScriptAi::builder().with_workflow().build();

    let source = r#"
        await workflow.define("workflow-a", [
            { id: "s1", type: "initialize", config: { goal: "A" }, transitions: [{ condition: "on_success", next: "end" }] }
        ]);
        await workflow.define("workflow-b", [
            { id: "s1", type: "initialize", config: { goal: "B" }, transitions: [{ condition: "on_success", next: "end" }] }
        ]);
        const listResult = await workflow.list();
        listResult;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::Array(arr) => {
            assert_eq!(arr.len(), 2);
            let names: Vec<String> = arr
                .iter()
                .filter_map(|v| match v {
                    DriftValue::Object(obj) => match obj.get("name") {
                        Some(DriftValue::String(s)) => Some(s.as_ref().clone()),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
            assert!(names.contains(&"workflow-a".to_string()));
            assert!(names.contains(&"workflow-b".to_string()));
        }
        _ => panic!("Expected Array result"),
    }
}

#[tokio::test]
async fn test_workflow_get_definition() {
    let ai = DriftScriptAi::builder().with_workflow().build();

    let source = r#"
        await workflow.define("get-test", [
            { id: "init", type: "initialize", config: { goal: "Test" }, transitions: [{ condition: "on_success", next: "end" }] }
        ], {}, "A test workflow");
        const def = await workflow.get("get-test");
        def;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::Object(ref obj) => {
            assert_eq!(
                get_string_field(&result, "name").unwrap(),
                "get-test"
            );
            assert_eq!(
                get_number_field(&result, "step_count").unwrap(),
                1.0
            );
            if let Some(DriftValue::Array(steps)) = obj.get("steps") {
                assert_eq!(steps.len(), 1);
                if let DriftValue::Object(step_obj) = &steps[0] {
                    assert_eq!(
                        match step_obj.get("id") {
                            Some(DriftValue::String(s)) => s.as_ref().clone(),
                            _ => "".to_string(),
                        },
                        "init"
                    );
                }
            }
        }
        _ => panic!("Expected Object result"),
    }
}

#[tokio::test]
async fn test_workflow_run_nonexistent_returns_error() {
    let ai = DriftScriptAi::builder().with_workflow().build();

    let source = r#"
        const result = await workflow.run("nonexistent-workflow");
        result;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    assert!(matches!(
        get_bool_field(&result, "success"),
        Some(false)
    ));
    let error = get_string_field(&result, "error").unwrap();
    assert!(error.contains("not found"));
}

// ============================================================================
// Category 4: Middleware Integration Tests
// ============================================================================

#[tokio::test]
async fn test_middleware_pre_request_modifies_messages() {
    let mock_response = GenerateResponse {
        text: "Mock response".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let mock_provider = Arc::new(Mutex::new(MockProvider::new(vec![mock_response])));
    let mock_provider_clone = mock_provider.clone();

    let provider_arc: Arc<Mutex<Box<dyn TextGenerator>>> =
        Arc::new(Mutex::new(Box::new(mock_provider)));

    let ai = DriftScriptAi::builder()
        .with_llm(provider_arc)
        .with_extensions()
        .build();

    let extensions = ai.extensions().unwrap();
    let hooks = extensions.middleware_hooks();
    let mut guard = hooks.lock().await;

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
                            "PRE-MIDDLEWARE: Be concise.".to_string(),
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

    guard.push(MiddlewareHook {
        pre_request: Some(pre),
        post_response: None,
    });
    drop(guard);

    let source = r#"
        const result = await llm.chat("Hello");
        result;
    "#;

    let _result = run_script_with_ai(source, &ai).await.unwrap();

    let captured = mock_provider_clone.lock().await.last_messages().cloned();
    assert!(captured.is_some());
    let messages = captured.unwrap();
    assert_eq!(messages.len(), 2, "Should have 2 messages: system + user");

    match &messages[0] {
        aisdk::core::messages::Message::System(sys) => {
            assert!(sys.content.contains("PRE-MIDDLEWARE"));
        }
        other => panic!("Expected System message, got {other:?}"),
    }
}

#[tokio::test]
async fn test_middleware_post_response_modifies_response() {
    let mock_response = GenerateResponse {
        text: "Original response text".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let llm_binding = LlmBinding::with_mock(vec![mock_response]);

    let ai = DriftScriptAi::builder()
        .with_llm(llm_binding.provider())
        .with_extensions()
        .build();

    let extensions = ai.extensions().unwrap();
    let hooks = extensions.middleware_hooks();
    let mut guard = hooks.lock().await;

    let post: NativeFn = Arc::new(|args| {
        Box::pin(async move {
            if let DriftValue::Object(ctx) = &args[0] {
                let mut modified = ctx.clone();
                if let Some(DriftValue::String(resp)) = modified.get("response") {
                    modified.insert(
                        "response".to_string(),
                        DriftValue::String(Arc::new(format!(
                            "[POST-MIDDLEWARE] {}",
                            resp.as_ref()
                        ))),
                    );
                }
                return DriftValue::Object(modified);
            }
            args[0].clone()
        })
    });

    guard.push(MiddlewareHook {
        pre_request: None,
        post_response: Some(post),
    });
    drop(guard);

    let source = r#"
        const result = await llm.chat("Hello");
        result.text;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::String(s) => {
            assert!(s.as_ref().starts_with("[POST-MIDDLEWARE]"));
            assert!(s.as_ref().contains("Original response text"));
        }
        _ => panic!("Expected String result"),
    }
}

#[tokio::test]
async fn test_middleware_both_hooks_chain() {
    let mock_response = GenerateResponse {
        text: "LLM response".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let mock_provider = Arc::new(Mutex::new(MockProvider::new(vec![mock_response])));
    let mock_provider_clone = mock_provider.clone();

    let provider_arc: Arc<Mutex<Box<dyn TextGenerator>>> =
        Arc::new(Mutex::new(Box::new(mock_provider)));

    let pre_called = Arc::new(Mutex::new(false));
    let post_called = Arc::new(Mutex::new(false));
    let pre_called_clone = pre_called.clone();
    let post_called_clone = post_called.clone();

    let ai = DriftScriptAi::builder()
        .with_llm(provider_arc)
        .with_extensions()
        .build();

    let extensions = ai.extensions().unwrap();
    let hooks = extensions.middleware_hooks();
    let mut guard = hooks.lock().await;

    let pre: NativeFn = Arc::new(move |args| {
        let called = pre_called_clone.clone();
        Box::pin(async move {
            let mut c = called.lock().await;
            *c = true;
            args[0].clone()
        })
    });

    let post: NativeFn = Arc::new(move |args| {
        let called = post_called_clone.clone();
        Box::pin(async move {
            let mut c = called.lock().await;
            *c = true;
            args[0].clone()
        })
    });

    guard.push(MiddlewareHook {
        pre_request: Some(pre),
        post_response: Some(post),
    });
    drop(guard);

    let source = r#"
        await llm.chat("Test message");
    "#;

    let _ = run_script_with_ai(source, &ai).await.unwrap();

    assert!(*pre_called.lock().await, "pre_request should have been called");
    assert!(*post_called.lock().await, "post_response should have been called");
    assert!(mock_provider_clone.lock().await.last_messages().is_some());
}

#[tokio::test]
async fn test_middleware_stream_triggers_hooks() {
    let mock_response = GenerateResponse {
        text: "Stream content".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let llm_binding = LlmBinding::with_mock(vec![mock_response]);

    let post_called = Arc::new(Mutex::new(false));
    let post_called_clone = post_called.clone();

    let ai = DriftScriptAi::builder()
        .with_llm(llm_binding.provider())
        .with_extensions()
        .build();

    let extensions = ai.extensions().unwrap();
    let hooks = extensions.middleware_hooks();
    let mut guard = hooks.lock().await;

    let post: NativeFn = Arc::new(move |args| {
        let called = post_called_clone.clone();
        Box::pin(async move {
            let mut c = called.lock().await;
            *c = true;
            if let DriftValue::Object(ctx) = &args[0] {
                let mut modified = ctx.clone();
                if let Some(DriftValue::String(resp)) = modified.get("response") {
                    modified.insert(
                        "response".to_string(),
                        DriftValue::String(Arc::new(format!(
                            "[STREAM] {}",
                            resp.as_ref()
                        ))),
                    );
                }
                return DriftValue::Object(modified);
            }
            args[0].clone()
        })
    });

    guard.push(MiddlewareHook {
        pre_request: None,
        post_response: Some(post),
    });
    drop(guard);

    let source = r#"
        const result = await llm.stream("Hello");
        result.text;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::String(s) => {
            assert!(s.as_ref().starts_with("[STREAM]"));
            assert!(s.as_ref().contains("Stream content"));
        }
        _ => panic!("Expected String result"),
    }

    assert!(*post_called.lock().await);
}

#[tokio::test]
async fn test_middleware_multiple_hooks_order() {
    let mock_response = GenerateResponse {
        text: "base".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let llm_binding = LlmBinding::with_mock(vec![mock_response]);

    let ai = DriftScriptAi::builder()
        .with_llm(llm_binding.provider())
        .with_extensions()
        .build();

    let extensions = ai.extensions().unwrap();
    let hooks = extensions.middleware_hooks();
    let mut guard = hooks.lock().await;

    let post1: NativeFn = Arc::new(|args| {
        Box::pin(async move {
            if let DriftValue::Object(ctx) = &args[0] {
                let mut modified = ctx.clone();
                if let Some(DriftValue::String(resp)) = modified.get("response") {
                    modified.insert(
                        "response".to_string(),
                        DriftValue::String(Arc::new(format!(
                            "[A] {}",
                            resp.as_ref()
                        ))),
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
                        DriftValue::String(Arc::new(format!(
                            "[B] {}",
                            resp.as_ref()
                        ))),
                    );
                }
                return DriftValue::Object(modified);
            }
            args[0].clone()
        })
    });

    guard.push(MiddlewareHook {
        pre_request: None,
        post_response: Some(post1),
    });
    guard.push(MiddlewareHook {
        pre_request: None,
        post_response: Some(post2),
    });
    drop(guard);

    let source = r#"
        const result = await llm.chat("Hi");
        result.text;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::String(s) => {
            assert_eq!(s.as_ref(), "[B] [A] base");
        }
        _ => panic!("Expected String result"),
    }
}

#[tokio::test]
async fn test_middleware_without_extensions_no_hooks() {
    let mock_response = GenerateResponse {
        text: "No middleware applied".to_string(),
        tool_calls: vec![],
        is_finished: true,
        ..Default::default()
    };
    let llm_binding = LlmBinding::with_mock(vec![mock_response]);

    let ai = DriftScriptAi::builder().with_llm(llm_binding.provider()).build();

    assert!(ai.extensions().is_none());
    assert!(ai.llm().unwrap().middleware_hooks().is_none());

    let source = r#"
        const result = await llm.chat("Hello");
        result.text;
    "#;

    let result = run_script_with_ai(source, &ai).await.unwrap();

    match result {
        DriftValue::String(s) => assert_eq!(s.as_ref(), "No middleware applied"),
        _ => panic!("Expected String result"),
    }
}
