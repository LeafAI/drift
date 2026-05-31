//! Integration tests for Drift Script execution engine.
//!
//! These tests verify end-to-end script interpretation, async execution,
//! module import/export, and standard library integration.

use std::path::PathBuf;
use std::sync::Arc;

use drift_script::{
    DriftValue, Interpreter, ModuleError, ModuleLoader, PromiseHandle,
    RuntimeError, ScriptParser,
    promise_all, promise_race,
};
use drift_script_stdlib::BindingRegistry;
use tempfile::TempDir;

type InterpretResult = Result<DriftValue, RuntimeError>;

async fn run_script(source: &str) -> InterpretResult {
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    interp.evaluate(&stmts).await
}

async fn run_script_with_stdlib(source: &str) -> InterpretResult {
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let registry = BindingRegistry::new();
    registry.register_to(&interp);
    interp.evaluate(&stmts).await
}

fn write_temp_drift_file(dir: &TempDir, name: &str, content: &str) -> PathBuf {
    let path = dir.path().join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("failed to create parent dir");
    }
    std::fs::write(&path, content).expect("failed to write drift file");
    path
}

// ============================================================================
// Category 1: Basic Interpretation
// ============================================================================

#[tokio::test]
async fn test_variable_const_declaration_and_access() {
    let result = run_script("const x = 42; x").await.unwrap();
    assert!(matches!(result, DriftValue::Number(42.0)));
}

#[tokio::test]
async fn test_variable_let_declaration_and_mutation() {
    let result = run_script("let x = 1; x = x + 9; x").await.unwrap();
    assert!(matches!(result, DriftValue::Number(10.0)));
}

#[tokio::test]
async fn test_const_reassignment_errors() {
    let source = "const x = 1; x = 2;";
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let result = interp.evaluate(&stmts).await;
    assert!(result.is_err(), "const reassignment should error");
}

#[tokio::test]
async fn test_if_else_branch_true() {
    let result = run_script("if (1 > 0) { 100 } else { 200 }")
        .await
        .unwrap();
    assert!(matches!(result, DriftValue::Number(100.0)));
}

#[tokio::test]
async fn test_if_else_branch_false() {
    let result = run_script("if (1 < 0) { 100 } else { 200 }")
        .await
        .unwrap();
    assert!(matches!(result, DriftValue::Number(200.0)));
}

#[tokio::test]
async fn test_if_without_else_when_false() {
    let result = run_script("if (false) { 42 }").await.unwrap();
    assert!(matches!(result, DriftValue::Undefined));
}

#[tokio::test]
async fn test_while_loop_accumulation() {
    let result = run_script("let sum = 0; let i = 1; while (i <= 5) { sum = sum + i; i = i + 1; }; sum")
        .await
        .unwrap();
    assert!(matches!(result, DriftValue::Number(15.0)));
}

#[tokio::test]
async fn test_for_of_loop_iteration() {
    let result = run_script("let product = 1; for (const n of [2, 3, 4]) { product = product * n; }; product")
        .await
        .unwrap();
    assert!(matches!(result, DriftValue::Number(24.0)));
}

#[tokio::test]
async fn test_function_declaration_and_call() {
    let result = run_script("function double(x) { return x * 2; } double(21)")
        .await
        .unwrap();
    assert!(matches!(result, DriftValue::Number(42.0)));
}

#[tokio::test]
async fn test_nested_function_calls() {
    let result = run_script(
        "function outer() { function inner() { return 42; } return inner(); } outer()",
    )
    .await
    .unwrap();
    assert!(matches!(result, DriftValue::Number(42.0)));
}

#[tokio::test]
async fn test_closure_captures_outer_variable() {
    let result = run_script(
        "function make_counter(start) { return function() { return start; }; } const counter = make_counter(99); counter()",
    )
    .await
    .unwrap();
    assert!(matches!(result, DriftValue::Number(99.0)));
}

#[tokio::test]
async fn test_arrow_function() {
    let result = run_script("const square = x => x * x; square(7)")
        .await
        .unwrap();
    assert!(matches!(result, DriftValue::Number(49.0)));
}

#[tokio::test]
async fn test_try_catch_error_handling() {
    let result = run_script("try { throw 'boom'; } catch (e) { e }")
        .await
        .unwrap();
    if let DriftValue::String(s) = result {
        assert_eq!(*s, "boom");
    } else {
        panic!("expected string, got {:?}", result);
    }
}

#[tokio::test]
async fn test_try_catch_with_finally() {
    let result = run_script(
        "let result = ''; try { throw 'err'; } catch (e) { result = result + 'catch'; } finally { result = result + '-finally'; }; result",
    )
    .await
    .unwrap();
    if let DriftValue::String(s) = result {
        assert_eq!(*s, "catch-finally");
    } else {
        panic!("expected string, got {:?}", result);
    }
}

#[tokio::test]
async fn test_null_equality() {
    let result = run_script("null == null").await.unwrap();
    assert!(matches!(result, DriftValue::Bool(true)));
}

#[tokio::test]
async fn test_string_concatenation() {
    let result = run_script("'hello' + ' ' + 'world'")
        .await
        .unwrap();
    if let DriftValue::String(s) = result {
        assert_eq!(*s, "hello world");
    } else {
        panic!("expected string, got {:?}", result);
    }
}

#[tokio::test]
async fn test_template_literal() {
    let result = run_script("const name = 'drift'; `Hello ${name}!`")
        .await
        .unwrap();
    if let DriftValue::String(s) = result {
        assert_eq!(*s, "Hello drift!");
    } else {
        panic!("expected string, got {:?}", result);
    }
}

#[tokio::test]
async fn test_array_literal() {
    let source = "const arr = [10, 20, 30];";
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    interp.evaluate(&stmts).await.unwrap();
    let arr = interp.env().get("arr").unwrap();
    if let DriftValue::Array(values) = arr {
        assert_eq!(values.len(), 3);
        assert!(matches!(&values[1], DriftValue::Number(20.0)));
    } else {
        panic!("expected array, got {:?}", arr);
    }
}

#[tokio::test]
async fn test_object_literal_and_member_access() {
    let result = run_script("const obj = { x: 5, y: 10 }; obj.x + obj.y")
        .await
        .unwrap();
    assert!(matches!(result, DriftValue::Number(15.0)));
}

#[tokio::test]
async fn test_block_scope_isolation() {
    let result = run_script("const x = 1; { const x = 999; }; x")
        .await
        .unwrap();
    assert!(matches!(result, DriftValue::Number(1.0)));
}

#[tokio::test]
async fn test_reference_error_on_undefined_variable() {
    let result = run_script("undeclared_var").await;
    assert!(result.is_err());
    match result.unwrap_err() {
        RuntimeError::Reference(msg) => {
            assert!(msg.contains("undeclared_var"));
        }
        other => panic!("expected Reference error, got: {:?}", other),
    }
}

#[tokio::test]
async fn test_type_error_on_invalid_operation() {
    let result = run_script("null + 1").await;
    assert!(result.is_err());
    assert!(matches!(result.unwrap_err(), RuntimeError::Type(_)));
}

#[tokio::test]
async fn test_typeof_operator() {
    let result = run_script("typeof 42").await.unwrap();
    if let DriftValue::String(s) = result {
        assert_eq!(*s, "number");
    } else {
        panic!("expected string, got {:?}", result);
    }
}

#[tokio::test]
async fn test_conditional_ternary_expression() {
    let result = run_script("true ? 'yes' : 'no'").await.unwrap();
    if let DriftValue::String(s) = result {
        assert_eq!(*s, "yes");
    } else {
        panic!("expected string, got {:?}", result);
    }
}

#[tokio::test]
async fn test_logical_and_short_circuit() {
    let result = run_script("false && 42").await.unwrap();
    assert!(matches!(result, DriftValue::Bool(false)));
}

#[tokio::test]
async fn test_logical_or_short_circuit() {
    let result = run_script("true || 42").await.unwrap();
    assert!(matches!(result, DriftValue::Bool(true)));
}

#[tokio::test]
async fn test_strict_equality_vs_loose() {
    let strict = run_script("5 === '5'").await.unwrap();
    let loose = run_script("5 == '5'").await.unwrap();
    assert!(matches!(strict, DriftValue::Bool(false)));
    assert!(matches!(loose, DriftValue::Bool(true)));
}

// ============================================================================
// Category 2: Async Execution
// ============================================================================

#[tokio::test]
async fn test_async_function_returns_promise() {
    let source = "async function compute() { return 42; } compute()";
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let result = interp.evaluate(&stmts).await.unwrap();
    assert!(matches!(result, DriftValue::Promise(_)));
}

#[tokio::test]
async fn test_await_resolves_promise() {
    let source = "async function compute() { return 42; } async function main() { const result = await compute(); return result; } main()";
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let result = interp.evaluate(&stmts).await.unwrap();
    if let DriftValue::Promise(handle) = result {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let value = handle.get_value().expect("promise should be resolved");
        assert!(matches!(value, DriftValue::Number(42.0)));
    } else {
        panic!("expected promise, got {:?}", result);
    }
}

#[tokio::test]
async fn test_multiple_async_functions_complete() {
    let source = r#"
        async function fa() { return 10; }
        async function fb() { return 20; }
        async function main() {
            const a = await fa();
            const b = await fb();
            return a + b;
        }
        main()
    "#;
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let result = interp.evaluate(&stmts).await.unwrap();

    if let DriftValue::Promise(handle) = result {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let value = handle.get_value().expect("promise should be resolved");
        assert!(matches!(value, DriftValue::Number(30.0)));
    } else {
        panic!("expected promise, got {:?}", result);
    }
}

#[tokio::test]
async fn test_await_on_non_promise_returns_value_directly() {
    let source = r#"
        async function main() {
            const x = await 99;
            return x;
        }
        main()
    "#;
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let result = interp.evaluate(&stmts).await.unwrap();

    if let DriftValue::Promise(handle) = result {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let value = handle.get_value().expect("promise should be resolved");
        assert!(matches!(value, DriftValue::Number(99.0)));
    } else {
        panic!("expected promise, got {:?}", result);
    }
}

#[tokio::test]
async fn test_promise_all_resolves_all_promises() {
    let h1 = PromiseHandle::new();
    let h2 = PromiseHandle::new();
    let h3 = PromiseHandle::new();

    h1.resolve(DriftValue::Number(1.0));
    h2.resolve(DriftValue::Number(2.0));
    h3.resolve(DriftValue::Number(3.0));

    let result = promise_all(vec![h1, h2, h3]).await;
    if let DriftValue::Array(values) = result {
        assert_eq!(values.len(), 3);
        assert!(matches!(&values[0], DriftValue::Number(1.0)));
        assert!(matches!(&values[1], DriftValue::Number(2.0)));
        assert!(matches!(&values[2], DriftValue::Number(3.0)));
    } else {
        panic!("expected array, got {:?}", result);
    }
}

#[tokio::test]
async fn test_promise_all_with_empty_vec() {
    let result = promise_all(vec![]).await;
    if let DriftValue::Array(values) = result {
        assert!(values.is_empty());
    } else {
        panic!("expected array, got {:?}", result);
    }
}

#[tokio::test]
async fn test_promise_race_returns_first_resolved() {
    let h1 = PromiseHandle::new();
    let h2 = PromiseHandle::new();

    h1.resolve(DriftValue::String(Arc::new("first".to_string())));
    h2.resolve(DriftValue::String(Arc::new("second".to_string())));

    let result = promise_race(vec![h1, h2]).await;
    if let DriftValue::String(s) = result {
        assert_eq!(*s, "first");
    } else {
        panic!("expected string, got {:?}", result);
    }
}

#[tokio::test]
async fn test_promise_all_waits_for_deferred_resolution() {
    let h1 = PromiseHandle::new();
    let h2 = PromiseHandle::new();

    h1.resolve(DriftValue::Number(10.0));

    let h2_clone = h2.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        h2_clone.resolve(DriftValue::Number(20.0));
    });

    let result = promise_all(vec![h1, h2]).await;
    if let DriftValue::Array(values) = result {
        assert_eq!(values.len(), 2);
        assert!(matches!(&values[0], DriftValue::Number(10.0)));
        assert!(matches!(&values[1], DriftValue::Number(20.0)));
    } else {
        panic!("expected array, got {:?}", result);
    }
}

#[tokio::test]
async fn test_promise_race_waits_for_first_resolution() {
    let h1 = PromiseHandle::new();
    let h2 = PromiseHandle::new();

    let h1_clone = h1.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        h1_clone.resolve(DriftValue::String(Arc::new("fast".to_string())));
    });

    let h2_clone = h2.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        h2_clone.resolve(DriftValue::String(Arc::new("slow".to_string())));
    });

    let result = promise_race(vec![h1, h2]).await;
    if let DriftValue::String(s) = result {
        assert_eq!(*s, "fast");
    } else {
        panic!("expected string, got {:?}", result);
    }
}

#[tokio::test]
async fn test_promise_handle_rejection() {
    let handle = PromiseHandle::new();
    handle.reject(DriftValue::String(Arc::new("failed".to_string())));
    assert!(handle.is_rejected());
    assert!(!handle.is_resolved());

    let value = handle.get_value().expect("should have rejection value");
    if let DriftValue::String(s) = value {
        assert_eq!(*s, "failed");
    } else {
        panic!("expected string, got {:?}", value);
    }
}

#[tokio::test]
async fn test_promise_handle_state_transitions() {
    let handle = PromiseHandle::new();
    assert!(handle.is_pending());
    assert!(!handle.is_resolved());
    assert!(!handle.is_rejected());

    handle.resolve(DriftValue::Number(42.0));
    assert!(!handle.is_pending());
    assert!(handle.is_resolved());
    assert!(!handle.is_rejected());
}

// ============================================================================
// Category 3: Module Import/Export
// ============================================================================

#[tokio::test]
async fn test_import_export_const() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(&dir, "lib.drift", "export const ANSWER = 42;");
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { ANSWER } from './lib.drift'; export const result = ANSWER;",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let result = module.get_export("result").expect("result not found");
    assert!(matches!(result, DriftValue::Number(42.0)));
}

#[tokio::test]
async fn test_import_export_function() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "math.drift",
        "export function add(a, b) { return a + b; }",
    );
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { add } from './math.drift'; export const sum = add(3, 4);",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let sum = module.get_export("sum").expect("sum not found");
    assert!(matches!(sum, DriftValue::Number(7.0)));
}

#[tokio::test]
async fn test_multiple_exports_from_single_module() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "constants.drift",
        "export const PI = 3.14; export const E = 2.71;",
    );
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { PI, E } from './constants.drift'; export const sum = PI + E;",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let sum = module.get_export("sum").expect("sum not found");
    if let DriftValue::Number(n) = sum {
        assert!((n - 5.85).abs() < 0.01);
    } else {
        panic!("expected number, got {:?}", sum);
    }
}

#[tokio::test]
async fn test_circular_dependency_detection() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "a.drift",
        "import { b } from './b.drift'; export const a = 1;",
    );
    write_temp_drift_file(
        &dir,
        "b.drift",
        "import { a } from './a.drift'; export const b = 2;",
    );

    let a_path = dir.path().join("a.drift");
    let mut loader = ModuleLoader::new();
    let result = loader.load(&a_path).await;

    assert!(result.is_err());
    match result.unwrap_err() {
        ModuleError::CircularDependency { path, chain } => {
            assert!(!chain.is_empty());
            assert!(path.contains("a.drift") || path.contains("b.drift"));
        }
        other => panic!("expected CircularDependency, got: {:?}", other),
    }
}

#[tokio::test]
async fn test_import_not_found_error() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(&dir, "lib.drift", "export const foo = 1;");
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { nonexistent } from './lib.drift';",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let result = loader.load(&main_path).await;

    assert!(result.is_err());
    match result.unwrap_err() {
        ModuleError::ImportNotFound { name, from } => {
            assert_eq!(name, "nonexistent");
            assert_eq!(from, "./lib.drift");
        }
        other => panic!("expected ImportNotFound, got: {:?}", other),
    }
}

#[tokio::test]
async fn test_file_not_found_error() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { foo } from './nonexistent.drift';",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let result = loader.load(&main_path).await;

    assert!(result.is_err());
    match result.unwrap_err() {
        ModuleError::FileNotFound { path } => {
            assert!(path.contains("nonexistent.drift"));
        }
        other => panic!("expected FileNotFound, got: {:?}", other),
    }
}

#[tokio::test]
async fn test_non_relative_import_error() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { foo } from 'some-package';",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let result = loader.load(&main_path).await;

    assert!(result.is_err());
    match result.unwrap_err() {
        ModuleError::InvalidSource { module_source } => {
            assert_eq!(module_source, "some-package");
        }
        other => panic!("expected InvalidSource, got: {:?}", other),
    }
}

#[tokio::test]
async fn test_namespace_import() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "math.drift",
        "export const add = 1; export const sub = 2;",
    );
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import * as Math from './math.drift'; export const result = Math;",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let result = module.get_export("result").expect("result not found");
    if let DriftValue::Object(map) = result {
        assert!(map.contains_key("add"));
        assert!(map.contains_key("sub"));
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_import_with_alias() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(&dir, "lib.drift", "export const myValue = 99;");
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { myValue as val } from './lib.drift'; export const result = val;",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let result = module.get_export("result").expect("result not found");
    assert!(matches!(result, DriftValue::Number(99.0)));
}

#[tokio::test]
async fn test_reexport_chain() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(&dir, "base.drift", "export const BASE_VALUE = 100;");
    write_temp_drift_file(
        &dir,
        "middle.drift",
        "export { BASE_VALUE } from './base.drift'; export const MIDDLE_VALUE = 200;",
    );
    write_temp_drift_file(
        &dir,
        "top.drift",
        "import { BASE_VALUE, MIDDLE_VALUE } from './middle.drift'; export const sum = BASE_VALUE + MIDDLE_VALUE;",
    );

    let top_path = dir.path().join("top.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&top_path).await.expect("load failed");

    let sum = module.get_export("sum").expect("sum not found");
    assert!(matches!(sum, DriftValue::Number(300.0)));
}

#[tokio::test]
async fn test_module_caching() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(&dir, "shared.drift", "export const value = 42;");
    write_temp_drift_file(
        &dir,
        "a.drift",
        "import { value } from './shared.drift'; export const a_val = value;",
    );
    write_temp_drift_file(
        &dir,
        "b.drift",
        "import { value } from './shared.drift'; export const b_val = value;",
    );
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { a_val } from './a.drift'; import { b_val } from './b.drift'; export const total = a_val + b_val;",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let total = module.get_export("total").expect("total not found");
    assert!(matches!(total, DriftValue::Number(84.0)));

    let shared_path = dir.path().join("shared.drift");
    let shared_canonical = shared_path.canonicalize().expect("canonicalize");
    assert!(loader.is_cached(&shared_canonical));
}

#[tokio::test]
async fn test_nested_directory_import() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "utils/math.drift",
        "export function square(x) { return x * x; }",
    );
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { square } from './utils/math.drift'; export const result = square(6);",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let result = module.get_export("result").expect("result not found");
    assert!(matches!(result, DriftValue::Number(36.0)));
}

// ============================================================================
// Category 4: Standard Library Integration
// ============================================================================

#[tokio::test]
async fn test_fs_write_and_read_roundtrip() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let file_path = dir.path().join("test.txt");
    let path_str = file_path.to_str().unwrap().to_string();

    let write_source = format!("fs.write('{}', 'hello from drift')", path_str);
    let result = run_script_with_stdlib(&write_source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(
            matches!(map.get("bytesWritten"), Some(DriftValue::Number(n)) if *n > 0.0),
            "expected positive bytesWritten, got {:?}",
            map.get("bytesWritten")
        );
    } else {
        panic!("expected object, got {:?}", result);
    }

    assert_eq!(
        std::fs::read_to_string(&file_path).unwrap(),
        "hello from drift"
    );

    let read_source = format!("fs.read('{}')", path_str);
    let result = run_script_with_stdlib(&read_source).await.unwrap();

    if let DriftValue::Object(map) = result {
        if let Some(DriftValue::String(content)) = map.get("content") {
            assert_eq!(content.as_str(), "hello from drift");
        } else {
            panic!("expected content string");
        }
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_fs_exists_returns_true_for_existing_file() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let file_path = dir.path().join("exists.txt");
    std::fs::write(&file_path, "data").unwrap();
    let path_str = file_path.to_str().unwrap().to_string();

    let source = format!("fs.exists('{}')", path_str);
    let result = run_script_with_stdlib(&source).await.unwrap();
    assert!(matches!(result, DriftValue::Bool(true)));
}

#[tokio::test]
async fn test_fs_exists_returns_false_for_nonexistent_file() {
    let source = "fs.exists('/nonexistent/path/file.txt')";
    let result = run_script_with_stdlib(source).await.unwrap();
    assert!(matches!(result, DriftValue::Bool(false)));
}

#[tokio::test]
async fn test_fs_read_nonexistent_file_returns_error() {
    let source = "fs.read('/nonexistent/file.txt')";
    let result = run_script_with_stdlib(source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(map.get("error").is_some(), "expected error key in result");
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_fs_write_creates_parent_directories() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let file_path = dir.path().join("deep/nested/dir/output.txt");
    let path_str = file_path.to_str().unwrap().to_string();

    let source = format!("fs.write('{}', 'nested content')", path_str);
    let result = run_script_with_stdlib(&source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(matches!(map.get("bytesWritten"), Some(DriftValue::Number(n)) if *n > 0.0));
    } else {
        panic!("expected object, got {:?}", result);
    }

    assert!(file_path.exists());
    assert_eq!(std::fs::read_to_string(&file_path).unwrap(), "nested content");
}

#[tokio::test]
async fn test_console_log_returns_undefined() {
    let source = "console.log('test message')";
    let result = run_script_with_stdlib(source).await.unwrap();
    assert!(matches!(result, DriftValue::Undefined));
}

#[tokio::test]
async fn test_console_error_returns_undefined() {
    let source = "console.error('error message')";
    let result = run_script_with_stdlib(source).await.unwrap();
    assert!(matches!(result, DriftValue::Undefined));
}

#[tokio::test]
async fn test_shell_exec_echo_command() {
    let source = "shell.exec('echo hello_integration')";
    let result = run_script_with_stdlib(source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(matches!(map.get("code"), Some(DriftValue::Number(0.0))));
        if let Some(DriftValue::String(stdout)) = map.get("stdout") {
            assert!(stdout.contains("hello_integration"));
        } else {
            panic!("expected stdout string");
        }
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_shell_exec_nonzero_exit_code() {
    let source = "shell.exec('exit 7')";
    let result = run_script_with_stdlib(source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(matches!(map.get("code"), Some(DriftValue::Number(7.0))));
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_shell_exec_empty_command_returns_error() {
    let source = "shell.exec('   ')";
    let result = run_script_with_stdlib(source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(map.get("error").is_some(), "expected error key for empty command");
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_shell_exec_with_cwd() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let dir_str = dir.path().to_str().unwrap().to_string();
    let canonical = dir.path().canonicalize().unwrap();
    let canonical_str = canonical.to_str().unwrap().to_string();

    let source = format!("shell.exec('pwd', '{}')", dir_str);
    let result = run_script_with_stdlib(&source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(matches!(map.get("code"), Some(DriftValue::Number(0.0))));
        if let Some(DriftValue::String(stdout)) = map.get("stdout") {
            let trimmed = stdout.trim().to_string();
            assert!(
                trimmed == dir_str || trimmed == canonical_str,
                "expected cwd in stdout, got: {}",
                trimmed
            );
        } else {
            panic!("expected stdout string");
        }
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_fs_write_and_delete_roundtrip() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let file_path = dir.path().join("to_delete.txt");
    let path_str = file_path.to_str().unwrap().to_string();

    let write_source = format!("fs.write('{}', 'temporary')", path_str);
    run_script_with_stdlib(&write_source).await.unwrap();
    assert!(file_path.exists());

    let delete_source = format!("fs.delete('{}')", path_str);
    let result = run_script_with_stdlib(&delete_source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(matches!(map.get("deleted"), Some(DriftValue::Bool(true))));
    } else {
        panic!("expected object, got {:?}", result);
    }
    assert!(!file_path.exists());
}

#[tokio::test]
async fn test_fs_info_returns_file_metadata() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let file_path = dir.path().join("info_test.txt");
    std::fs::write(&file_path, "metadata test").unwrap();
    let path_str = file_path.to_str().unwrap().to_string();

    let source = format!("fs.info('{}')", path_str);
    let result = run_script_with_stdlib(&source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(matches!(map.get("isFile"), Some(DriftValue::Bool(true))));
        assert!(matches!(map.get("isDirectory"), Some(DriftValue::Bool(false))));
        assert!(map.contains_key("size"));
        assert!(map.contains_key("modified"));
    } else {
        panic!("expected object, got {:?}", result);
    }
}
