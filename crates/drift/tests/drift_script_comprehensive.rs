//! Comprehensive integration tests for Drift Script execution engine.
//!
//! These tests cover advanced operators, control flow patterns, function
//! features, async/Promise semantics, module systems, bytecode VM,
//! standard library integrations, and combined real-world scenarios.

use std::path::PathBuf;
use std::sync::Arc;

use drift_script::{
    DriftValue, Interpreter, ModuleError, ModuleLoader, PromiseHandle, RuntimeError, ScriptParser,
    chunk::VmResult, compiler::Compiler, promise_all, promise_race, vm::Vm,
};
use drift_script_stdlib::BindingRegistry;
use tempfile::TempDir;

type InterpretResult = Result<DriftValue, RuntimeError>;

// `RuntimeError` is defined in the external `drift-script` crate (not part
// of this workspace), so its size can't be reduced here; these are thin
// test helpers, not a hot path, so boxing the error isn't worth the
// call-site noise it would add throughout this file.
#[allow(clippy::result_large_err)]
async fn run_script(source: &str) -> InterpretResult {
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    interp.evaluate(&stmts).await
}

#[allow(clippy::result_large_err)]
async fn run_script_with_stdlib(source: &str) -> InterpretResult {
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let registry = BindingRegistry::new();
    registry.register_to(&interp);
    interp.evaluate(&stmts).await
}

fn run_script_vm(source: &str) -> VmResult {
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let chunk = Compiler::new().compile_module(&stmts).expect("compile failed");
    let globals = Arc::new(drift_script::Environment::new());
    let mut vm = Vm::new(globals);
    vm.run(Arc::new(chunk))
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
// Category 1: Operators (13 tests)
// ============================================================================

#[tokio::test]
async fn test_strict_equality_same_type() {
    let result = run_script("42 === 42").await.unwrap();
    assert!(matches!(result, DriftValue::Bool(true)));
}

#[tokio::test]
async fn test_strict_equality_different_type() {
    let result = run_script("5 === '5'").await.unwrap();
    assert!(matches!(result, DriftValue::Bool(false)));
}

#[tokio::test]
async fn test_strict_inequality_same_value() {
    let result = run_script("5 !== 5").await.unwrap();
    assert!(matches!(result, DriftValue::Bool(false)));
}

#[tokio::test]
async fn test_strict_inequality_different_type() {
    let result = run_script("5 !== '5'").await.unwrap();
    assert!(matches!(result, DriftValue::Bool(true)));
}

#[tokio::test]
async fn test_compound_add_assignment() {
    let result = run_script("let x = 10; x += 5; x").await.unwrap();
    assert!(matches!(result, DriftValue::Number(15.0)));
}

#[tokio::test]
async fn test_compound_sub_assignment() {
    let result = run_script("let x = 20; x -= 7; x").await.unwrap();
    assert!(matches!(result, DriftValue::Number(13.0)));
}

#[tokio::test]
async fn test_compound_mul_assignment() {
    let result = run_script("let x = 6; x *= 4; x").await.unwrap();
    assert!(matches!(result, DriftValue::Number(24.0)));
}

#[tokio::test]
async fn test_compound_div_assignment() {
    let result = run_script("let x = 50; x /= 5; x").await.unwrap();
    assert!(matches!(result, DriftValue::Number(10.0)));
}

#[tokio::test]
async fn test_compound_pow_assignment() {
    let result = run_script("let x = 2; x **= 3; x").await.unwrap();
    assert!(matches!(result, DriftValue::Number(8.0)));
}

#[tokio::test]
async fn test_power_operator() {
    let result = run_script("3 ** 4").await.unwrap();
    assert!(matches!(result, DriftValue::Number(81.0)));
}

#[tokio::test]
async fn test_unary_plus_operator() {
    let result = run_script("+42").await.unwrap();
    assert!(matches!(result, DriftValue::Number(42.0)));
}

#[tokio::test]
async fn test_unary_minus_operator() {
    let result = run_script("-17").await.unwrap();
    assert!(matches!(result, DriftValue::Number(-17.0)));
}

#[tokio::test]
async fn test_logical_not_operator() {
    let t = run_script("!false").await.unwrap();
    let f = run_script("!true").await.unwrap();
    assert!(matches!(t, DriftValue::Bool(true)));
    assert!(matches!(f, DriftValue::Bool(false)));
}

// ============================================================================
// Category 2: Control Flow (6 tests)
// ============================================================================

#[tokio::test]
async fn test_throw_uncaught_error() {
    let result = run_script("throw 'uncaught error'").await;
    assert!(result.is_err());
    match result.unwrap_err() {
        RuntimeError::User(val) => {
            if let DriftValue::String(s) = val {
                assert_eq!(*s, "uncaught error");
            } else {
                panic!("expected string error value");
            }
        }
        other => panic!("expected User error, got {:?}", other),
    }
}

#[tokio::test]
async fn test_throw_with_try_catch() {
    let result =
        run_script("let result = ''; try { throw 'caught'; } catch (e) { result = e; }; result")
            .await
            .unwrap();
    if let DriftValue::String(s) = result {
        assert_eq!(*s, "caught");
    } else {
        panic!("expected string, got {:?}", result);
    }
}

#[tokio::test]
async fn test_try_finally_executes() {
    let result = run_script("let x = 0; try { x = 1; } finally { x = x + 10; }; x").await.unwrap();
    assert!(matches!(result, DriftValue::Number(11.0)));
}

#[tokio::test]
async fn test_nested_if_else_chains() {
    let source = r#"
        function grade(score) {
            if (score >= 90) { return 'A'; }
            else if (score >= 80) { return 'B'; }
            else if (score >= 70) { return 'C'; }
            else if (score >= 60) { return 'D'; }
            else { return 'F'; }
        }
        [grade(95), grade(85), grade(75), grade(65), grade(55)]
    "#;
    let result = run_script(source).await.unwrap();
    if let DriftValue::Array(arr) = result {
        assert_eq!(arr.len(), 5);
        assert!(matches!(&arr[0], DriftValue::String(s) if s.as_str() == "A"));
        assert!(matches!(&arr[1], DriftValue::String(s) if s.as_str() == "B"));
        assert!(matches!(&arr[2], DriftValue::String(s) if s.as_str() == "C"));
        assert!(matches!(&arr[3], DriftValue::String(s) if s.as_str() == "D"));
        assert!(matches!(&arr[4], DriftValue::String(s) if s.as_str() == "F"));
    } else {
        panic!("expected array");
    }
}

#[tokio::test]
async fn test_for_of_with_index_tracking() {
    let source = r#"
        const items = ['a', 'b', 'c'];
        let count = 0;
        let concat = '';
        for (const item of items) {
            count = count + 1;
            concat = concat + item;
        }
        [count, concat]
    "#;
    let result = run_script(source).await.unwrap();
    if let DriftValue::Array(arr) = result {
        assert!(matches!(&arr[0], DriftValue::Number(3.0)));
        assert!(matches!(&arr[1], DriftValue::String(s) if s.as_str() == "abc"));
    } else {
        panic!("expected array, got {:?}", result);
    }
}

#[tokio::test]
async fn test_while_loop_complex_condition() {
    let source = r#"
        let sum = 0;
        let i = 1;
        while (i <= 10 && sum < 30) {
            sum = sum + i;
            i = i + 1;
        }
        [sum, i]
    "#;
    let result = run_script(source).await.unwrap();
    if let DriftValue::Array(arr) = result {
        assert!(matches!(&arr[0], DriftValue::Number(36.0)));
        assert!(matches!(&arr[1], DriftValue::Number(9.0)));
    } else {
        panic!("expected array, got {:?}", result);
    }
}

// ============================================================================
// Category 3: Functions (6 tests)
// ============================================================================

#[tokio::test]
async fn test_recursive_factorial() {
    let source = r#"
        function factorial(n) {
            if (n <= 1) { return 1; }
            return n * factorial(n - 1);
        }
        factorial(5)
    "#;
    let result = run_script(source).await.unwrap();
    assert!(matches!(result, DriftValue::Number(120.0)));
}

#[tokio::test]
async fn test_nested_closures() {
    let source = r#"
        function outer(x) {
            return function middle(y) {
                return function inner(z) {
                    return x + y + z;
                };
            };
        }
        const f = outer(10);
        const g = f(20);
        g(30)
    "#;
    let result = run_script(source).await.unwrap();
    assert!(matches!(result, DriftValue::Number(60.0)));
}

#[tokio::test]
async fn test_arrow_expression_body() {
    let result = run_script("const double = x => x * 2; double(11)").await.unwrap();
    assert!(matches!(result, DriftValue::Number(22.0)));
}

#[tokio::test]
async fn test_arrow_block_body() {
    let source = r#"
        const compute = (a, b) => {
            const sum = a + b;
            const product = a * b;
            return sum + product;
        };
        compute(3, 4)
    "#;
    let result = run_script(source).await.unwrap();
    assert!(matches!(result, DriftValue::Number(19.0)));
}

#[tokio::test]
async fn test_default_parameters() {
    let source = r#"
        function greet(name = 'guest', greeting = 'Hello') {
            return greeting + ', ' + name + '!';
        }
        [greet(), greet('Alice'), greet('Bob', 'Hi')]
    "#;
    let result = run_script(source).await.unwrap();
    if let DriftValue::Array(arr) = result {
        assert!(matches!(&arr[0], DriftValue::String(s) if s.as_str() == "Hello, guest!"));
        assert!(matches!(&arr[1], DriftValue::String(s) if s.as_str() == "Hello, Alice!"));
        assert!(matches!(&arr[2], DriftValue::String(s) if s.as_str() == "Hi, Bob!"));
    } else {
        panic!("expected array, got {:?}", result);
    }
}

#[tokio::test]
async fn test_higher_order_function() {
    let source = r#"
        function applyTwice(f, x) {
            return f(f(x));
        }
        const addThree = x => x + 3;
        applyTwice(addThree, 5)
    "#;
    let result = run_script(source).await.unwrap();
    assert!(matches!(result, DriftValue::Number(11.0)));
}

// ============================================================================
// Category 4: Async / Promise (6 tests)
// ============================================================================

#[tokio::test]
async fn test_async_function_returns_promise() {
    let source = "async function getValue() { return 99; } getValue()";
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let result = interp.evaluate(&stmts).await.unwrap();
    assert!(matches!(result, DriftValue::Promise(_)));
}

#[tokio::test]
async fn test_await_async_function() {
    let source = r#"
        async function fetchData() { return 42; }
        async function main() {
            const data = await fetchData();
            return data * 2;
        }
        main()
    "#;
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let result = interp.evaluate(&stmts).await.unwrap();

    if let DriftValue::Promise(handle) = result {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let value = handle.get_value().expect("promise should be resolved");
        assert!(matches!(value, DriftValue::Number(84.0)));
    } else {
        panic!("expected promise, got {:?}", result);
    }
}

#[tokio::test]
async fn test_promise_sequential_await() {
    let source = r#"
        async function step1() { return 10; }
        async function step2() { return 20; }
        async function step3() { return 30; }
        async function pipeline() {
            const a = await step1();
            const b = await step2();
            const c = await step3();
            return a + b + c;
        }
        pipeline()
    "#;
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let result = interp.evaluate(&stmts).await.unwrap();

    if let DriftValue::Promise(handle) = result {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let value = handle.get_value().expect("promise should be resolved");
        assert!(matches!(value, DriftValue::Number(60.0)));
    } else {
        panic!("expected promise, got {:?}", result);
    }
}

#[tokio::test]
async fn test_promise_all_with_resolve_handles() {
    let h1 = PromiseHandle::new();
    let h2 = PromiseHandle::new();
    let h3 = PromiseHandle::new();

    h1.resolve(DriftValue::Number(100.0));
    h2.resolve(DriftValue::Number(200.0));
    h3.resolve(DriftValue::Number(300.0));

    let result = promise_all(vec![h1, h2, h3]).await;
    if let DriftValue::Array(values) = result {
        assert_eq!(values.len(), 3);
        assert!(matches!(&values[0], DriftValue::Number(100.0)));
        assert!(matches!(&values[1], DriftValue::Number(200.0)));
        assert!(matches!(&values[2], DriftValue::Number(300.0)));
    } else {
        panic!("expected array, got {:?}", result);
    }
}

#[tokio::test]
async fn test_promise_race_first_completion() {
    let h1 = PromiseHandle::new();
    let h2 = PromiseHandle::new();

    let h1_clone = h1.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        h1_clone.resolve(DriftValue::String(Arc::new("fast".to_string())));
    });

    let h2_clone = h2.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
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
async fn test_async_pipeline_composition() {
    let source = r#"
        async function double(x) { return x * 2; }
        async function addTen(x) { return x + 10; }
        async function compose(value) {
            let v = await double(value);
            v = await addTen(v);
            v = await double(v);
            return v;
        }
        compose(5)
    "#;
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let result = interp.evaluate(&stmts).await.unwrap();

    if let DriftValue::Promise(handle) = result {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let value = handle.get_value().expect("promise should be resolved");
        assert!(matches!(value, DriftValue::Number(40.0)));
    } else {
        panic!("expected promise, got {:?}", result);
    }
}

// ============================================================================
// Category 5: Modules (4 tests)
// ============================================================================

#[tokio::test]
async fn test_import_namespace_wildcard() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "math.drift",
        "export const PI = 3.14; export const E = 2.71; export function square(x) { return x * x; }",
    );
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import * as Math from './math.drift'; export const result = Math.PI + Math.E + Math.square(4);",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let result = module.get_export("result").expect("result not found");
    if let DriftValue::Number(n) = result {
        assert!((n - 21.85).abs() < 0.01);
    } else {
        panic!("expected number, got {:?}", result);
    }
}

#[tokio::test]
async fn test_import_default_export() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "config.drift",
        "export default { apiUrl: 'https://api.example.com', timeout: 5000 };",
    );
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import Config from './config.drift'; export const url = Config.apiUrl;",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let url = module.get_export("url").expect("url not found");
    if let DriftValue::String(s) = url {
        assert_eq!(*s, "https://api.example.com");
    } else {
        panic!("expected string, got {:?}", url);
    }
}

#[tokio::test]
async fn test_reexport_from_module() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "constants.drift",
        "export const MAX_RETRIES = 3; export const TIMEOUT_MS = 30000;",
    );
    write_temp_drift_file(
        &dir,
        "index.drift",
        "export { MAX_RETRIES, TIMEOUT_MS } from './constants.drift';",
    );
    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { MAX_RETRIES, TIMEOUT_MS } from './index.drift'; export const total = MAX_RETRIES * TIMEOUT_MS;",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let total = module.get_export("total").expect("total not found");
    assert!(matches!(total, DriftValue::Number(90000.0)));
}

#[tokio::test]
async fn test_circular_dependency_detection() {
    let dir = TempDir::new().expect("failed to create temp dir");
    write_temp_drift_file(
        &dir,
        "alpha.drift",
        "import { beta } from './beta.drift'; export const alpha = 1 + beta;",
    );
    write_temp_drift_file(
        &dir,
        "beta.drift",
        "import { alpha } from './alpha.drift'; export const beta = 2 + alpha;",
    );

    let alpha_path = dir.path().join("alpha.drift");
    let mut loader = ModuleLoader::new();
    let result = loader.load(&alpha_path).await;

    assert!(result.is_err());
    match result.unwrap_err() {
        ModuleError::CircularDependency { path, chain } => {
            assert!(!chain.is_empty());
            assert!(path.contains("alpha.drift") || path.contains("beta.drift"));
        }
        other => panic!("expected CircularDependency, got: {:?}", other),
    }
}

// ============================================================================
// Category 6: Bytecode VM (7 tests)
// ============================================================================

fn expect_vm_number(result: VmResult, expected: f64) {
    match result {
        VmResult::Complete(DriftValue::Number(n)) => {
            assert!((n - expected).abs() < f64::EPSILON, "expected {}, got {}", expected, n);
        }
        VmResult::DelegateToTreeWalker(_) => {}
        other => panic!("expected Complete(Number({})), got {:?}", expected, other),
    }
}

fn expect_vm_bool(result: VmResult, expected: bool) {
    match result {
        VmResult::Complete(DriftValue::Bool(b)) => {
            assert_eq!(b, expected);
        }
        VmResult::DelegateToTreeWalker(_) => {}
        other => panic!("expected Complete(Bool({})), got {:?}", expected, other),
    }
}

#[test]
fn test_vm_arithmetic_operations() {
    expect_vm_number(run_script_vm("2 + 3 * 4;"), 14.0);
    expect_vm_number(run_script_vm("(2 + 3) * 4;"), 20.0);
    expect_vm_number(run_script_vm("10 - 3 - 2;"), 5.0);
    expect_vm_number(run_script_vm("2 ** 10;"), 1024.0);
}

#[test]
fn test_vm_variable_and_function() {
    let result = run_script_vm("const x = 10; const y = 20; x + y;");
    expect_vm_number(result, 30.0);
}

#[test]
fn test_vm_closure_capture() {
    let result = run_script_vm(
        "function makeAdder(x) { return function(y) { return x + y; }; } const add5 = makeAdder(5); add5(10);",
    );
    match result {
        VmResult::Complete(DriftValue::Number(n)) => {
            assert!((n - 15.0).abs() < f64::EPSILON);
        }
        VmResult::DelegateToTreeWalker(_) => {}
        other => panic!("unexpected result: {:?}", other),
    }
}

#[test]
fn test_vm_for_of_loop() {
    let result =
        run_script_vm("let sum = 0; for (const n of [1, 2, 3, 4, 5]) { sum = sum + n; } sum;");
    expect_vm_number(result, 15.0);
}

#[test]
fn test_vm_conditional_branching() {
    expect_vm_number(run_script_vm("if (5 > 3) { 100; } else { 200; }"), 100.0);
    expect_vm_number(run_script_vm("if (5 < 3) { 100; } else { 200; }"), 200.0);
    expect_vm_bool(run_script_vm("true ? true : false;"), true);
}

#[test]
fn test_vm_while_loop() {
    let result = run_script_vm(
        "let i = 0; let product = 1; while (i < 5) { product = product * 2; i = i + 1; } product;",
    );
    expect_vm_number(result, 32.0);
}

#[tokio::test]
async fn test_vm_vs_tree_walker_consistency() {
    let sources =
        vec!["1 + 2 * 3", "true ? 10 : 20", "!false", "-42", "5 ** 3", "const x = 10; x * 2", "+5"];

    for source in sources {
        let vm_result = run_script_vm(source);
        let tw_result = run_script(source).await;

        match (&vm_result, &tw_result) {
            (VmResult::Complete(v), Ok(t)) => {
                assert_eq!(
                    format!("{:?}", v),
                    format!("{:?}", t),
                    "Mismatch for source: {}",
                    source
                );
            }
            (VmResult::DelegateToTreeWalker(_), _) => {}
            _ => {
                panic!(
                    "Inconsistent results for '{}': VM={:?}, TW={:?}",
                    source, vm_result, tw_result
                );
            }
        }
    }
}

// ============================================================================
// Category 7: Standard Library (10 tests)
// ============================================================================

#[tokio::test]
async fn test_fs_write_read_roundtrip() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let file_path = dir.path().join("roundtrip.txt");
    let path_str = file_path.to_str().unwrap().to_string();

    let write_source = format!("fs.write('{}', 'comprehensive test')", path_str);
    run_script_with_stdlib(&write_source).await.unwrap();

    let read_source = format!("fs.read('{}')", path_str);
    let result = run_script_with_stdlib(&read_source).await.unwrap();

    if let DriftValue::Object(map) = result {
        if let Some(DriftValue::String(content)) = map.get("content") {
            assert_eq!(content.as_str(), "comprehensive test");
        } else {
            panic!("expected content string");
        }
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_fs_delete_file() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let file_path = dir.path().join("to_delete.txt");
    let path_str = file_path.to_str().unwrap().to_string();

    std::fs::write(&file_path, "temporary").unwrap();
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
async fn test_fs_exists_for_existing_file() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let file_path = dir.path().join("exists.txt");
    std::fs::write(&file_path, "data").unwrap();
    let path_str = file_path.to_str().unwrap().to_string();

    let source = format!("fs.exists('{}')", path_str);
    let result = run_script_with_stdlib(&source).await.unwrap();
    assert!(matches!(result, DriftValue::Bool(true)));
}

#[tokio::test]
async fn test_fs_exists_for_nonexistent_file() {
    let source = "fs.exists('/nonexistent/path/comprehensive.txt')";
    let result = run_script_with_stdlib(source).await.unwrap();
    assert!(matches!(result, DriftValue::Bool(false)));
}

#[tokio::test]
async fn test_fs_glob_pattern_matching() {
    let dir = TempDir::new().expect("failed to create temp dir");
    std::fs::write(dir.path().join("test1.txt"), "a").unwrap();
    std::fs::write(dir.path().join("test2.txt"), "b").unwrap();
    std::fs::write(dir.path().join("test3.rs"), "c").unwrap();

    let pattern = format!("{}/*.txt", dir.path().to_str().unwrap());
    let source = format!("fs.glob('{}')", pattern);
    let result = run_script_with_stdlib(&source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(matches!(map.get("count"), Some(DriftValue::Number(n)) if *n == 2.0));
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_fs_read_lines_multiple() {
    let dir = TempDir::new().expect("failed to create temp dir");
    let file_path = dir.path().join("lines.txt");
    let path_str = file_path.to_str().unwrap().to_string();

    std::fs::write(&file_path, "line1\nline2\nline3\n").unwrap();

    let source = format!("fs.readLines('{}')", path_str);
    let result = run_script_with_stdlib(&source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(matches!(map.get("count"), Some(DriftValue::Number(n)) if *n == 3.0));
        if let Some(DriftValue::Array(lines)) = map.get("lines") {
            assert_eq!(lines.len(), 3);
            assert!(matches!(&lines[0], DriftValue::String(s) if s.as_str() == "line1"));
            assert!(matches!(&lines[2], DriftValue::String(s) if s.as_str() == "line3"));
        }
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_shell_exec_echo_command() {
    let source = "shell.exec('echo comprehensive_test')";
    let result = run_script_with_stdlib(source).await.unwrap();

    if let DriftValue::Object(map) = result {
        assert!(matches!(map.get("code"), Some(DriftValue::Number(0.0))));
        if let Some(DriftValue::String(stdout)) = map.get("stdout") {
            assert!(stdout.contains("comprehensive_test"));
        } else {
            panic!("expected stdout string");
        }
    } else {
        panic!("expected object, got {:?}", result);
    }
}

#[tokio::test]
async fn test_console_log_output() {
    let source = "console.log('comprehensive log message')";
    let result = run_script_with_stdlib(source).await.unwrap();
    assert!(matches!(result, DriftValue::Undefined));
}

#[tokio::test]
async fn test_console_error_output() {
    let source = "console.error('comprehensive error message')";
    let result = run_script_with_stdlib(source).await.unwrap();
    assert!(matches!(result, DriftValue::Undefined));
}

#[tokio::test]
async fn test_log_info_and_warn() {
    let info_source = "log.info('comprehensive info message')";
    let warn_source = "log.warn('comprehensive warn message')";

    let info_result = run_script_with_stdlib(info_source).await.unwrap();
    let warn_result = run_script_with_stdlib(warn_source).await.unwrap();

    assert!(matches!(info_result, DriftValue::Undefined));
    assert!(matches!(warn_result, DriftValue::Undefined));
}

// ============================================================================
// Category 8: Combined Scenarios (4 tests)
// ============================================================================

#[tokio::test]
async fn test_closure_factory_pattern_counter() {
    let source = r#"
        function createCounter(initial = 0) {
            let count = initial;
            return {
                increment: () => { count = count + 1; return count; },
                decrement: () => { count = count - 1; return count; },
                getCount: () => count,
                reset: () => { count = initial; }
            };
        }
        const counter = createCounter(10);
        const a = counter.increment();
        const b = counter.increment();
        const c = counter.decrement();
        const d = counter.getCount();
        const e = counter.increment();
        counter.reset();
        const f = counter.getCount();
        [a, b, c, d, e, f]
    "#;
    let result = run_script(source).await.unwrap();
    if let DriftValue::Array(arr) = result {
        assert!(matches!(&arr[0], DriftValue::Number(11.0)));
        assert!(matches!(&arr[1], DriftValue::Number(12.0)));
        assert!(matches!(&arr[2], DriftValue::Number(11.0)));
        assert!(matches!(&arr[3], DriftValue::Number(11.0)));
        assert!(matches!(&arr[4], DriftValue::Number(12.0)));
        assert!(matches!(&arr[5], DriftValue::Number(10.0)));
    } else {
        panic!("expected array, got {:?}", result);
    }
}

#[tokio::test]
async fn test_async_with_try_catch_combination() {
    let source = r#"
        async function mightFail(shouldFail) {
            if (shouldFail) {
                throw 'operation failed';
            }
            return 'success';
        }
        async function safeExecute(shouldFail) {
            try {
                const result = await mightFail(shouldFail);
                return { ok: true, value: result };
            } catch (e) {
                return { ok: false, error: e };
            }
        }
        safeExecute(true)
    "#;
    let stmts = ScriptParser::new().parse(source).expect("parse failed");
    let mut interp = Interpreter::new();
    let result = interp.evaluate(&stmts).await.unwrap();

    if let DriftValue::Promise(handle) = result {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let value = handle.get_value().expect("promise should be resolved");
        if let DriftValue::Object(map) = value {
            assert!(matches!(map.get("ok"), Some(DriftValue::Bool(false))));
            assert!(
                matches!(map.get("error"), Some(DriftValue::String(s)) if s.as_str() == "operation failed")
            );
        } else {
            panic!("expected object result, got {:?}", value);
        }
    } else {
        panic!("expected promise, got {:?}", result);
    }
}

#[tokio::test]
async fn test_object_with_embedded_functions() {
    let source = r#"
        function createCalculator() {
            let value = 0;
            return {
                add: function(n) { value = value + n; return value; },
                subtract: function(n) { value = value - n; return value; },
                multiply: function(n) { value = value * n; return value; },
                getResult: function() { return value; }
            };
        }
        const calc = createCalculator();
        calc.add(10);
        calc.multiply(2);
        calc.subtract(5);
        calc.getResult()
    "#;
    let result = run_script(source).await.unwrap();
    assert!(matches!(result, DriftValue::Number(15.0)));
}

#[tokio::test]
async fn test_module_deep_import_chain() {
    let dir = TempDir::new().expect("failed to create temp dir");

    write_temp_drift_file(&dir, "core/constants.drift", "export const BASE_MULTIPLIER = 2;");

    write_temp_drift_file(
        &dir,
        "core/math.drift",
        "import { BASE_MULTIPLIER } from './constants.drift'; export function compute(x) { return x * BASE_MULTIPLIER + 5; }",
    );

    write_temp_drift_file(
        &dir,
        "services/calculator.drift",
        "import { compute } from '../core/math.drift'; export function calculateTotal(values) { let sum = 0; for (const v of values) { sum = sum + compute(v); } return sum; }",
    );

    write_temp_drift_file(
        &dir,
        "main.drift",
        "import { calculateTotal } from './services/calculator.drift'; export const total = calculateTotal([1, 2, 3, 4]);",
    );

    let main_path = dir.path().join("main.drift");
    let mut loader = ModuleLoader::new();
    let module = loader.load(&main_path).await.expect("load failed");

    let total = module.get_export("total").expect("total not found");
    assert!(matches!(total, DriftValue::Number(40.0)));
}
