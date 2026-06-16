//! Drift Script interpreter

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use thiserror::Error;

use crate::environment::Environment;
use crate::hir::TemplatePart;
use crate::hir::*;
use crate::promise::PromiseHandle;
use crate::value::{DriftFunction, DriftValue, NativeFn};

#[derive(Error, Debug)]
pub enum RuntimeError {
    #[error("Type error: {0}")]
    Type(String),

    #[error("Reference error: {0}")]
    Reference(String),

    #[error("Range error: {0}")]
    Range(String),

    #[error("Syntax error: {0}")]
    Syntax(String),

    #[error("Permission error: {0}")]
    Permission(String),

    #[error("Host error: {0}")]
    Host(String),

    #[error("Timeout error: {0}")]
    Timeout(String),

    #[error("User error: {0}")]
    User(DriftValue),

    #[error("Return: {0:?}")]
    Return(DriftValue),
}

pub type InterpretResult = Result<DriftValue, RuntimeError>;

/// Upper bound on dense-array growth from a single indexed assignment. Without
/// it, `a[1_000_000_000] = 1` forces a multi-gigabyte `Vec` allocation that
/// OOM-aborts the process. Real scripts build arrays incrementally and stay
/// far below this; an out-of-range index now yields a catchable `RangeError`.
pub(crate) const MAX_ARRAY_LENGTH: usize = 10_000_000;

/// Convert a JS number to a valid dense-array index, or `None` if it is not a
/// usable index: negative, fractional, non-finite, or `>= MAX_ARRAY_LENGTH`.
/// A bare `n as usize` saturates negatives to 0 and truncates fractions, which
/// silently aliases `a[-1]` / `a[1.9]` to element 0/1 (data corruption) and
/// lets an enormous index drive an OOM-sized allocation. Reads treat `None` as
/// `undefined`; writes reject it with a `RangeError`.
pub(crate) fn valid_array_index(n: f64) -> Option<usize> {
    if n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n < MAX_ARRAY_LENGTH as f64 {
        Some(n as usize)
    } else {
        None
    }
}

/// Upper bound on nested Drift Script function-call depth. Each call recurses
/// through the async interpreter, and one Drift-level frame costs roughly
/// 125 KB of native stack (large tree-walking async state machines). Unbounded
/// recursion (e.g. `function f() { return f(); } f();`) would exhaust the stack
/// and SIGSEGV the process — an uncatchable crash. Hitting this limit instead
/// yields a catchable `RangeError`.
///
/// 48 frames ≈ 6 MB of stack. The `drift` binary runs scripts on threads with
/// at least an 8 MB stack (main thread) or the enlarged worker stack configured
/// in `main.rs`, so the guard fires before the native ceiling. Embedders that
/// run the interpreter on smaller stacks (e.g. a default 2 MB worker thread)
/// must lower their effective recursion needs or enlarge the stack accordingly.
const MAX_CALL_DEPTH: usize = 48;

/// Upper bound on the structural nesting depth of a runtime [`DriftValue`].
///
/// `DriftValue::Array`/`Object` own their children, so `Clone`, the derived
/// `Drop`, and the recursive `to_string_value`/`Debug`/`PartialEq` impls all
/// recurse once per nesting level. The parser caps *source* nesting
/// (`parser::MAX_NESTING_DEPTH`), but a flat-source loop can still build an
/// arbitrarily deep value at runtime — e.g. `let a = []; while (..) { a = [a] }`
/// or `a[0] = a` — and the first clone/drop/compare/stringify of that value
/// then overflows the native stack and aborts the host (uncatchable). Rejecting
/// over-deep construction with a catchable `RangeError` closes that hole. The
/// cap is far above any realistic nesting yet well below the overflow threshold
/// (value frames are tiny), leaving headroom for the bounded extra depth a
/// nested assignment path can add on top of an inserted value.
pub(crate) const MAX_VALUE_DEPTH: usize = 256;

/// Returns true if `root`'s structural nesting depth exceeds `limit`.
///
/// Iterative (an explicit stack, never recursive) so the check itself cannot
/// overflow, and it early-exits the moment a node deeper than `limit` is seen,
/// so the wrapping exploit costs `O(limit)` rather than walking a huge value.
pub(crate) fn value_depth_exceeds(root: &DriftValue, limit: usize) -> bool {
    let mut stack: Vec<(&DriftValue, usize)> = vec![(root, 0)];
    while let Some((value, depth)) = stack.pop() {
        if depth > limit {
            return true;
        }
        match value {
            DriftValue::Array(arr) => {
                for item in arr {
                    stack.push((item, depth + 1));
                }
            }
            DriftValue::Object(map) => {
                for item in map.values() {
                    stack.push((item, depth + 1));
                }
            }
            _ => {}
        }
    }
    false
}

type EvalExprFuture = Pin<Box<dyn Future<Output = InterpretResult> + Send>>;
type EvalStmtFuture = Pin<Box<dyn Future<Output = InterpretResult> + Send>>;

pub struct Interpreter {
    env: Arc<Environment>,
    trace: bool,
    trace_json: bool,
    source: Option<Arc<String>>,
    call_depth: usize,
}

impl Interpreter {
    pub fn new() -> Self {
        Self {
            env: Arc::new(Environment::new()),
            trace: false,
            trace_json: false,
            source: None,
            call_depth: 0,
        }
    }

    pub fn with_env(env: Arc<Environment>) -> Self {
        Self { env, trace: false, trace_json: false, source: None, call_depth: 0 }
    }

    fn with_depth(mut self, depth: usize) -> Self {
        self.call_depth = depth;
        self
    }

    pub fn with_trace(mut self, trace: bool) -> Self {
        self.trace = trace;
        self
    }

    pub fn with_trace_json(mut self, json: bool) -> Self {
        self.trace_json = json;
        self
    }

    pub fn with_source(mut self, source: Option<Arc<String>>) -> Self {
        self.source = source;
        self
    }

    fn offset_line(&self, offset: u32) -> Option<u32> {
        let source = self.source.as_ref()?;
        let bytes = source.as_bytes();
        let end = offset.min(bytes.len() as u32) as usize;
        // count newlines up to offset; line numbers are 1-based
        let line = bytes[..end].iter().filter(|&&b| b == b'\n').count() as u32 + 1;
        Some(line)
    }

    pub fn env(&self) -> Arc<Environment> {
        self.env.clone()
    }

    pub async fn evaluate(&mut self, stmts: &[Stmt]) -> InterpretResult {
        let mut result = DriftValue::Undefined;
        for stmt in stmts {
            let span = stmt.span();
            let line = self.offset_line(span.start);
            if self.trace {
                if let Some(l) = line {
                    tracing::info!("[trace] L{}: {}", l, stmt_display(stmt));
                } else {
                    tracing::info!("[trace] {}", stmt_display(stmt));
                }
            }
            result = self.eval_stmt(stmt).await?;
            if self.trace {
                if let Some(l) = line {
                    if self.trace_json {
                        tracing::info!("[trace] L{}  => {}", l, value_json(&result));
                    } else {
                        tracing::info!("[trace] L{}  => {}", l, value_display(&result));
                    }
                } else if self.trace_json {
                    tracing::info!("[trace]   => {}", value_json(&result));
                } else {
                    tracing::info!("[trace]   => {}", value_display(&result));
                }
            }
        }
        Ok(result)
    }

    /// Evaluate using the bytecode compiler + VM (Phase 5a: sync-only).
    /// Async functions gracefully fall back to the tree-walker.
    pub fn evaluate_vm(&mut self, stmts: &[Stmt]) -> InterpretResult {
        let chunk = crate::compiler::Compiler::new()
            .compile_module(stmts)
            .map_err(|e| RuntimeError::Syntax(format!("Compile error: {e}")))?;
        let mut vm = crate::vm::Vm::new(self.env.clone());
        let result = vm.run(std::sync::Arc::new(chunk));
        match result {
            crate::chunk::VmResult::Complete(v) => Ok(v),
            crate::chunk::VmResult::Error(e) => Err(e),
            crate::chunk::VmResult::DelegateToTreeWalker(data) => {
                // Fall back to tree-walker for async calls
                futures::executor::block_on(
                    self.call_function(DriftValue::Function(data.func), data.args),
                )
            }
            crate::chunk::VmResult::Suspended(_) => {
                unreachable!("Phase 5a: VM is sync-only, await falls back to tree-walker")
            }
        }
    }

    fn eval_stmt(&mut self, stmt: &Stmt) -> EvalStmtFuture {
        let stmt = stmt.clone();
        let env = self.env.clone();
        let trace = self.trace;
        let trace_json = self.trace_json;
        let source = self.source.clone();
        let call_depth = self.call_depth;
        Box::pin(async move {
            let mut interp = Interpreter::with_env(env)
                .with_trace(trace)
                .with_trace_json(trace_json)
                .with_source(source)
                .with_depth(call_depth);
            interp.eval_stmt_inner(&stmt).await
        })
    }

    async fn eval_stmt_inner(&mut self, stmt: &Stmt) -> InterpretResult {
        match stmt {
            Stmt::VariableDecl { name, mutable, init, .. } => {
                let value = if let Some(init_expr) = init {
                    self.eval_expr_inner(init_expr).await?
                } else {
                    DriftValue::Undefined
                };
                if *mutable {
                    self.env.define_let(name.clone(), value.clone());
                } else {
                    self.env.define_const(name.clone(), value.clone());
                }
                Ok(value)
            }
            Stmt::FunctionDecl { name, async_, params, body, .. } => {
                let func = DriftFunction {
                    name: Some(name.clone()),
                    async_: *async_,
                    params: params.clone(),
                    body: body.clone(),
                    closure: self.env.clone(),
                    compiled_chunk: None,
                    compiled_upvalues: Vec::new(),
                };
                let value = DriftValue::Function(func);
                self.env.define_const(name.clone(), value.clone());
                Ok(DriftValue::Undefined)
            }
            Stmt::ExportDecl { decl, .. } => {
                let result = self.eval_stmt(decl).await?;
                if let Stmt::VariableDecl { name, .. } = decl.as_ref()
                    && let Some(value) = self.env.get(name)
                {
                    self.env.mark_exported(name.clone(), value);
                } else if let Stmt::FunctionDecl { name, .. } = decl.as_ref()
                    && let Some(value) = self.env.get(name)
                {
                    self.env.mark_exported(name.clone(), value);
                } else if let Stmt::Expr { .. } = decl.as_ref() {
                    self.env.define_const("default".to_string(), result.clone());
                    self.env.mark_exported("default".to_string(), result.clone());
                }
                Ok(result)
            }
            Stmt::ImportDecl { .. } => Ok(DriftValue::Undefined),
            Stmt::ReExportDecl { .. } => Ok(DriftValue::Undefined),
            Stmt::If { cond, then_branch, else_branch, .. } => {
                let cond_value = self.eval_expr_inner(cond).await?;
                if cond_value.is_truthy() {
                    let then_env = self.env.child_scope();
                    let mut then_interp = Interpreter::with_env(then_env)
                        .with_trace(self.trace)
                        .with_trace_json(self.trace_json)
                        .with_source(self.source.clone())
                        .with_depth(self.call_depth);
                    then_interp.evaluate(then_branch).await
                } else if let Some(else_branch) = else_branch {
                    let else_env = self.env.child_scope();
                    let mut else_interp = Interpreter::with_env(else_env)
                        .with_trace(self.trace)
                        .with_trace_json(self.trace_json)
                        .with_source(self.source.clone())
                        .with_depth(self.call_depth);
                    else_interp.evaluate(else_branch).await
                } else {
                    Ok(DriftValue::Undefined)
                }
            }
            Stmt::ForOf { var, iterable, body, .. } => {
                let iterable_value = self.eval_expr_inner(iterable).await?;
                let items = match iterable_value {
                    DriftValue::Array(arr) => arr,
                    _ => {
                        return Err(RuntimeError::Type(
                            "cannot iterate over non-array value".to_string(),
                        ));
                    }
                };

                let mut result = DriftValue::Undefined;
                for item in items {
                    let loop_env = self.env.child_scope();
                    let mut loop_interp = Interpreter::with_env(loop_env)
                        .with_trace(self.trace)
                        .with_trace_json(self.trace_json)
                        .with_source(self.source.clone())
                        .with_depth(self.call_depth);

                    if let Stmt::VariableDecl { name, mutable, .. } = var.as_ref() {
                        if *mutable {
                            loop_interp.env.define_let(name.clone(), item.clone());
                        } else {
                            loop_interp.env.define_const(name.clone(), item.clone());
                        }
                    }

                    result = loop_interp.evaluate(body).await?;
                }
                Ok(result)
            }
            Stmt::While { cond, body, .. } => {
                let mut result = DriftValue::Undefined;
                loop {
                    let cond_value = self.eval_expr_inner(cond).await?;
                    if !cond_value.is_truthy() {
                        break;
                    }
                    let loop_env = self.env.child_scope();
                    let mut loop_interp = Interpreter::with_env(loop_env)
                        .with_trace(self.trace)
                        .with_trace_json(self.trace_json)
                        .with_source(self.source.clone())
                        .with_depth(self.call_depth);
                    result = loop_interp.evaluate(body).await?;
                }
                Ok(result)
            }
            Stmt::Return { value, .. } => {
                let value = if let Some(expr) = value {
                    self.eval_expr_inner(expr).await?
                } else {
                    DriftValue::Undefined
                };
                Err(RuntimeError::Return(value))
            }
            Stmt::Throw { value, .. } => {
                let value = self.eval_expr_inner(value).await?;
                Err(RuntimeError::User(value))
            }
            Stmt::Try { body, catch_var, catch_body, finally, .. } => {
                let try_env = self.env.child_scope();
                let mut try_interp = Interpreter::with_env(try_env)
                    .with_trace(self.trace)
                    .with_trace_json(self.trace_json)
                    .with_source(self.source.clone())
                        .with_depth(self.call_depth);
                let result = try_interp.evaluate(body).await;

                match result {
                    Ok(v) => {
                        if let Some(finally_stmts) = finally {
                            let finally_env = self.env.child_scope();
                            let mut finally_interp = Interpreter::with_env(finally_env)
                                .with_trace(self.trace)
                                .with_trace_json(self.trace_json)
                                .with_source(self.source.clone())
                        .with_depth(self.call_depth);
                            finally_interp.evaluate(finally_stmts).await?;
                        }
                        Ok(v)
                    }
                    Err(RuntimeError::Return(v)) => {
                        if let Some(finally_stmts) = finally {
                            let finally_env = self.env.child_scope();
                            let mut finally_interp = Interpreter::with_env(finally_env)
                                .with_trace(self.trace)
                                .with_trace_json(self.trace_json)
                                .with_source(self.source.clone())
                        .with_depth(self.call_depth);
                            finally_interp.evaluate(finally_stmts).await?;
                        }
                        Err(RuntimeError::Return(v))
                    }
                    Err(e) => {
                        if catch_body.is_some() {
                            let catch_env = self.env.child_scope();
                            if let Some(var_name) = catch_var {
                                let error_value = match &e {
                                    RuntimeError::User(v) => v.clone(),
                                    _ => DriftValue::String(Arc::new(e.to_string())),
                                };
                                catch_env.define_var(var_name.clone(), error_value);
                            }
                            let mut catch_interp = Interpreter::with_env(catch_env)
                                .with_trace(self.trace)
                                .with_trace_json(self.trace_json)
                                .with_source(self.source.clone())
                        .with_depth(self.call_depth);
                            let catch_result =
                                catch_interp.evaluate(catch_body.as_ref().unwrap()).await?;
                            if let Some(finally_stmts) = finally {
                                let finally_env = self.env.child_scope();
                                let mut finally_interp = Interpreter::with_env(finally_env)
                                    .with_trace(self.trace)
                                    .with_trace_json(self.trace_json)
                                    .with_source(self.source.clone())
                        .with_depth(self.call_depth);
                                finally_interp.evaluate(finally_stmts).await?;
                            }
                            Ok(catch_result)
                        } else {
                            if let Some(finally_stmts) = finally {
                                let finally_env = self.env.child_scope();
                                let mut finally_interp = Interpreter::with_env(finally_env)
                                    .with_trace(self.trace)
                                    .with_trace_json(self.trace_json)
                                    .with_source(self.source.clone())
                        .with_depth(self.call_depth);
                                finally_interp.evaluate(finally_stmts).await?;
                            }
                            Err(e)
                        }
                    }
                }
            }
            Stmt::Block { body, .. } => {
                let block_env = self.env.child_scope();
                let mut block_interp = Interpreter::with_env(block_env)
                    .with_trace(self.trace)
                    .with_trace_json(self.trace_json)
                    .with_source(self.source.clone())
                        .with_depth(self.call_depth);
                block_interp.evaluate(body).await
            }
            Stmt::Expr { expr, .. } => self.eval_expr_inner(expr).await,
        }
    }

    fn eval_expr(&mut self, expr: &Expr) -> EvalExprFuture {
        let expr = expr.clone();
        let env = self.env.clone();
        let trace = self.trace;
        let trace_json = self.trace_json;
        let source = self.source.clone();
        let call_depth = self.call_depth;
        Box::pin(async move {
            let mut interp = Interpreter::with_env(env)
                .with_trace(trace)
                .with_trace_json(trace_json)
                .with_source(source)
                .with_depth(call_depth);
            interp.eval_expr_inner(&expr).await
        })
    }

    async fn eval_expr_inner(&mut self, expr: &Expr) -> InterpretResult {
        match expr {
            Expr::Number(n) => Ok(DriftValue::Number(*n)),
            Expr::String(s) => Ok(DriftValue::String(Arc::new(s.clone()))),
            Expr::Bool(b) => Ok(DriftValue::Bool(*b)),
            Expr::Null => Ok(DriftValue::Null),
            Expr::Undefined => Ok(DriftValue::Undefined),
            Expr::Regex { pattern, flags } => {
                Ok(DriftValue::Regex { pattern: pattern.clone(), flags: flags.clone() })
            }
            Expr::Ident(name) => self
                .env
                .get(name)
                .ok_or_else(|| RuntimeError::Reference(format!("{} is not defined", name))),
            Expr::Array(elements) => {
                let mut values = Vec::new();
                for elem in elements {
                    match elem {
                        ArrayElement::Expr(e) => values.push(self.eval_expr(e).await?),
                        ArrayElement::Spread(e) => {
                            if let DriftValue::Array(arr) = self.eval_expr(e).await? {
                                values.extend(arr);
                            }
                        }
                    }
                }
                let result = DriftValue::Array(values);
                if value_depth_exceeds(&result, MAX_VALUE_DEPTH) {
                    return Err(RuntimeError::Range(format!(
                        "value nesting depth exceeds maximum of {}",
                        MAX_VALUE_DEPTH
                    )));
                }
                Ok(result)
            }
            Expr::Object(properties) => {
                let mut map = HashMap::new();
                for prop in properties {
                    match prop {
                        ObjectProperty::KeyValue(key, value) => {
                            map.insert(key.clone(), self.eval_expr(value).await?);
                        }
                        ObjectProperty::Spread(expr) => {
                            if let DriftValue::Object(spread_map) = self.eval_expr(expr).await? {
                                for (k, v) in spread_map {
                                    map.insert(k, v);
                                }
                            }
                        }
                    }
                }
                let result = DriftValue::Object(map);
                if value_depth_exceeds(&result, MAX_VALUE_DEPTH) {
                    return Err(RuntimeError::Range(format!(
                        "value nesting depth exceeds maximum of {}",
                        MAX_VALUE_DEPTH
                    )));
                }
                Ok(result)
            }
            Expr::Lambda { async_, params, body } => {
                let body_stmts = match body {
                    LambdaBody::Expr(e) => {
                        vec![Stmt::Expr { expr: *e.clone(), span: Span::default() }]
                    }
                    LambdaBody::Block(stmts) => stmts.clone(),
                };
                let func = DriftFunction {
                    name: None,
                    async_: *async_,
                    params: params.clone(),
                    body: body_stmts,
                    closure: self.env.clone(),
                    compiled_chunk: None,
                    compiled_upvalues: Vec::new(),
                };
                Ok(DriftValue::Function(func))
            }
            Expr::Call { callee, args } => {
                let callee_value = self.eval_expr(callee).await?;
                let mut arg_values = Vec::new();
                for arg in args {
                    arg_values.push(self.eval_expr(arg).await?);
                }
                self.call_function(callee_value, arg_values).await
            }
            Expr::Member { object, property } => {
                let obj_value = self.eval_expr(object).await?;
                if property == "length" {
                    match &obj_value {
                        DriftValue::Array(arr) => return Ok(DriftValue::Number(arr.len() as f64)),
                        DriftValue::String(s) => {
                            return Ok(DriftValue::Number(s.chars().count() as f64));
                        }
                        DriftValue::Object(map) => {
                            if let Some(val) = map.get("length") {
                                return Ok(val.clone());
                            }
                            return Ok(DriftValue::Number(map.len() as f64));
                        }
                        _ => {}
                    }
                }
                match obj_value {
                    DriftValue::Object(map) => {
                        Ok(map.get(property).cloned().unwrap_or(DriftValue::Undefined))
                    }
                    _ => Err(RuntimeError::Type(
                        "cannot access property on non-object value".to_string(),
                    )),
                }
            }
            Expr::Index { object, index } => {
                let obj_value = self.eval_expr(object).await?;
                let index_value = self.eval_expr(index).await?;
                match (obj_value, index_value) {
                    (DriftValue::Array(arr), DriftValue::Number(n)) => {
                        match valid_array_index(n) {
                            Some(idx) if idx < arr.len() => Ok(arr[idx].clone()),
                            _ => Ok(DriftValue::Undefined),
                        }
                    }
                    (DriftValue::Object(map), DriftValue::String(key)) => {
                        Ok(map.get(key.as_ref()).cloned().unwrap_or(DriftValue::Undefined))
                    }
                    _ => Err(RuntimeError::Type("cannot index non-array value".to_string())),
                }
            }
            Expr::Unary { op, operand } => {
                let value = self.eval_expr(operand).await?;
                match op {
                    UnaryOp::Not => Ok(DriftValue::Bool(!value.is_truthy())),
                    UnaryOp::Negate => match value {
                        DriftValue::Number(n) => Ok(DriftValue::Number(-n)),
                        _ => Err(RuntimeError::Type("cannot negate non-number value".to_string())),
                    },
                    UnaryOp::Plus => match value {
                        DriftValue::Number(n) => Ok(DriftValue::Number(n)),
                        _ => Err(RuntimeError::Type(
                            "cannot apply unary plus to non-number value".to_string(),
                        )),
                    },
                    UnaryOp::Typeof => {
                        Ok(DriftValue::String(Arc::new(value.type_name().to_string())))
                    }
                }
            }
            Expr::Binary { op, left, right } => {
                let left_value = self.eval_expr(left).await?;

                if matches!(op, BinaryOp::And) {
                    if !left_value.is_truthy() {
                        return Ok(left_value);
                    }
                    return self.eval_expr(right).await;
                }
                if matches!(op, BinaryOp::Or) {
                    if left_value.is_truthy() {
                        return Ok(left_value);
                    }
                    return self.eval_expr(right).await;
                }

                let right_value = self.eval_expr(right).await?;

                match op {
                    BinaryOp::Eq => Ok(DriftValue::Bool(left_value == right_value)),
                    BinaryOp::NotEq => Ok(DriftValue::Bool(left_value != right_value)),
                    BinaryOp::StrictEq => {
                        Ok(DriftValue::Bool(Self::strict_eq(&left_value, &right_value)))
                    }
                    BinaryOp::StrictNotEq => {
                        Ok(DriftValue::Bool(!Self::strict_eq(&left_value, &right_value)))
                    }
                    BinaryOp::Lt => self.compare_numbers(&left_value, &right_value, |a, b| a < b),
                    BinaryOp::Gt => self.compare_numbers(&left_value, &right_value, |a, b| a > b),
                    BinaryOp::Lte => self.compare_numbers(&left_value, &right_value, |a, b| a <= b),
                    BinaryOp::Gte => self.compare_numbers(&left_value, &right_value, |a, b| a >= b),
                    BinaryOp::Add => self.add_values(left_value, right_value),
                    BinaryOp::Sub => self.binary_num_op(left_value, right_value, |a, b| a - b),
                    BinaryOp::Mul => self.binary_num_op(left_value, right_value, |a, b| a * b),
                    BinaryOp::Div => self.binary_num_op(left_value, right_value, |a, b| a / b),
                    BinaryOp::Rem => self.binary_num_op(left_value, right_value, |a, b| a % b),
                    BinaryOp::Pow => self.binary_num_op(left_value, right_value, |a, b| a.powf(b)),
                    BinaryOp::And | BinaryOp::Or => unreachable!(),
                }
            }
            Expr::Conditional { cond, then, else_ } => {
                let cond_value = self.eval_expr(cond).await?;
                if cond_value.is_truthy() {
                    self.eval_expr(then).await
                } else {
                    self.eval_expr(else_).await
                }
            }
            Expr::Assign { target, op, value } => {
                let value_result = self.eval_expr(value).await?;

                // Extract the variable name from nested targets (Member/Index)
                fn target_var(target: &Expr) -> Option<&str> {
                    match target {
                        Expr::Ident(name) => Some(name),
                        Expr::Member { object, .. } => target_var(object),
                        Expr::Index { object, .. } => target_var(object),
                        _ => None,
                    }
                }

                let var_name = match target_var(target.as_ref()) {
                    Some(name) => name.to_string(),
                    None => {
                        return Err(RuntimeError::Syntax("invalid assignment target".to_string()));
                    }
                };

                match target.as_ref() {
                    Expr::Ident(_) => {
                        let final_value = match op {
                            AssignOp::Eq => value_result,
                            _ => {
                                let current = self.env.get(&var_name).ok_or_else(|| {
                                    RuntimeError::Reference(format!("{} is not defined", var_name))
                                })?;
                                self.apply_compound_op(op, current, value_result)?
                            }
                        };
                        if !self.env.set(&var_name, final_value.clone()) {
                            return Err(RuntimeError::Reference(format!(
                                "cannot assign to {}",
                                var_name
                            )));
                        }
                        Ok(final_value)
                    }
                    Expr::Member { .. } | Expr::Index { .. } => {
                        // Collect the full access path (leaf-first) so nested
                        // targets like `a.b.c` / `a[i].b` mutate the innermost
                        // container instead of writing the leaf onto the root.
                        let mut segs: Vec<PathSeg> = Vec::new();
                        let mut cur = target.as_ref();
                        loop {
                            match cur {
                                Expr::Ident(_) => break,
                                Expr::Member { object, property } => {
                                    segs.push(PathSeg::Key(property.clone()));
                                    cur = object.as_ref();
                                }
                                Expr::Index { object, index } => {
                                    let iv = self.eval_expr(index).await?;
                                    segs.push(PathSeg::Index(iv));
                                    cur = object.as_ref();
                                }
                                _ => {
                                    return Err(RuntimeError::Syntax(
                                        "invalid assignment target".to_string(),
                                    ));
                                }
                            }
                        }
                        segs.reverse();
                        // The assigned value is nested at least one level inside
                        // the container, so bound it below the cap to keep the
                        // resulting value within `MAX_VALUE_DEPTH`. Without this,
                        // `a[0] = a` in a loop builds an ever-deeper value that
                        // aborts the host on its next clone/drop/compare.
                        if value_depth_exceeds(&value_result, MAX_VALUE_DEPTH - 1) {
                            return Err(RuntimeError::Range(format!(
                                "value nesting depth exceeds maximum of {}",
                                MAX_VALUE_DEPTH
                            )));
                        }
                        let mut root = self.env.get(&var_name).ok_or_else(|| {
                            RuntimeError::Reference(format!("{} is not defined", var_name))
                        })?;
                        self.assign_into(&mut root, &segs, op, value_result)?;
                        // Mutating a binding's contents is legal even for `const`,
                        // so bypass the const guard when writing the root back.
                        if !self.env.update_in_place(&var_name, root) {
                            return Err(RuntimeError::Reference(format!(
                                "{} is not defined",
                                var_name
                            )));
                        }
                        Ok(self.env.get(&var_name).unwrap_or(DriftValue::Undefined))
                    }
                    _ => Err(RuntimeError::Syntax("invalid assignment target".to_string())),
                }
            }
            Expr::Await(expr) => {
                let value = self.eval_expr(expr).await?;
                match value {
                    DriftValue::Promise(handle) => {
                        use std::future::Future;
                        use std::pin::Pin;
                        use std::task::{Context, Poll};

                        struct PromiseFuture {
                            handle: PromiseHandle,
                        }

                        impl Future for PromiseFuture {
                            type Output = Result<DriftValue, DriftValue>;

                            fn poll(
                                self: Pin<&mut Self>,
                                cx: &mut Context<'_>,
                            ) -> Poll<Self::Output> {
                                if let Some(result) = self.handle.get_result() {
                                    Poll::Ready(result)
                                } else {
                                    let waker = cx.waker().clone();
                                    let handle = self.handle.clone();
                                    handle.then(Box::new(move |v| {
                                        waker.wake_by_ref();
                                        v
                                    }));
                                    Poll::Pending
                                }
                            }
                        }

                        let fut = PromiseFuture { handle };
                        match fut.await {
                            Ok(v) => Ok(v),
                            Err(e) => Err(RuntimeError::User(e)),
                        }
                    }
                    _ => Ok(value),
                }
            }
            Expr::Template(parts) => {
                let mut result = String::new();
                for part in parts {
                    match part {
                        TemplatePart::String(s) => result.push_str(s),
                        TemplatePart::Expr(e) => {
                            let value = self.eval_expr(e).await?;
                            result.push_str(&value.to_string_value());
                        }
                    }
                }
                Ok(DriftValue::String(Arc::new(result)))
            }
        }
    }

    fn strict_eq(a: &DriftValue, b: &DriftValue) -> bool {
        match (a, b) {
            (DriftValue::Null, DriftValue::Null) => true,
            (DriftValue::Undefined, DriftValue::Undefined) => true,
            (DriftValue::Bool(x), DriftValue::Bool(y)) => x == y,
            (DriftValue::Number(x), DriftValue::Number(y)) => x == y,
            (DriftValue::String(x), DriftValue::String(y)) => x == y,
            (DriftValue::Array(x), DriftValue::Array(y)) => x == y,
            (DriftValue::Object(x), DriftValue::Object(y)) => x == y,
            _ => false,
        }
    }

    fn compare_numbers<F>(&self, a: &DriftValue, b: &DriftValue, f: F) -> InterpretResult
    where
        F: Fn(f64, f64) -> bool,
    {
        let a_num = a
            .to_number()
            .ok_or_else(|| RuntimeError::Type("cannot compare non-number values".to_string()))?;
        let b_num = b
            .to_number()
            .ok_or_else(|| RuntimeError::Type("cannot compare non-number values".to_string()))?;
        Ok(DriftValue::Bool(f(a_num, b_num)))
    }

    fn add_values(&self, a: DriftValue, b: DriftValue) -> InterpretResult {
        match (a, b) {
            (DriftValue::Number(x), DriftValue::Number(y)) => Ok(DriftValue::Number(x + y)),
            (DriftValue::String(x), DriftValue::String(y)) => {
                Ok(DriftValue::String(Arc::new(format!("{}{}", x, y))))
            }
            (DriftValue::String(x), y) => Ok(DriftValue::String(Arc::new(format!("{}{}", x, y)))),
            (x, DriftValue::String(y)) => Ok(DriftValue::String(Arc::new(format!("{}{}", x, y)))),
            _ => Err(RuntimeError::Type("cannot add non-number/string values".to_string())),
        }
    }

    fn binary_num_op<F>(&self, a: DriftValue, b: DriftValue, f: F) -> InterpretResult
    where
        F: Fn(f64, f64) -> f64,
    {
        let a_num = a.to_number().ok_or_else(|| {
            RuntimeError::Type("cannot perform operation on non-number values".to_string())
        })?;
        let b_num = b.to_number().ok_or_else(|| {
            RuntimeError::Type("cannot perform operation on non-number values".to_string())
        })?;
        Ok(DriftValue::Number(f(a_num, b_num)))
    }

    /// Applies a compound assignment operator (`=`, `+=`, `-=`, ...) to a
    /// current value and the right-hand value.
    fn apply_compound_op(
        &self,
        op: &AssignOp,
        current: DriftValue,
        value: DriftValue,
    ) -> InterpretResult {
        match op {
            AssignOp::Eq => Ok(value),
            AssignOp::AddEq => self.add_values(current, value),
            AssignOp::SubEq => self.binary_num_op(current, value, |a, b| a - b),
            AssignOp::MulEq => self.binary_num_op(current, value, |a, b| a * b),
            AssignOp::DivEq => self.binary_num_op(current, value, |a, b| a / b),
            AssignOp::PowEq => self.binary_num_op(current, value, |a, b| a.powf(b)),
        }
    }

    /// Walks `segs` into `container`, creating intermediate objects as needed,
    /// and assigns `value` (via `op`) at the leaf. Objects are keyed by string;
    /// arrays are indexed by number (string indices are parsed for backward
    /// compatibility) and grown with `Undefined` to fit.
    fn assign_into(
        &self,
        container: &mut DriftValue,
        segs: &[PathSeg],
        op: &AssignOp,
        value: DriftValue,
    ) -> Result<(), RuntimeError> {
        let (seg, rest) = match segs.split_first() {
            Some(pair) => pair,
            None => return Ok(()),
        };
        let is_leaf = rest.is_empty();

        match container {
            DriftValue::Object(map) => {
                let key = match seg {
                    PathSeg::Key(k) => k.clone(),
                    PathSeg::Index(DriftValue::String(s)) => s.to_string(),
                    PathSeg::Index(DriftValue::Number(n)) => n.to_string(),
                    PathSeg::Index(other) => {
                        return Err(RuntimeError::Type(format!(
                            "cannot index object with {}",
                            other.type_name()
                        )));
                    }
                };
                if is_leaf {
                    let current = map.get(&key).cloned().unwrap_or(DriftValue::Undefined);
                    let new_val = self.apply_compound_op(op, current, value)?;
                    map.insert(key, new_val);
                } else {
                    let child = map.entry(key).or_insert(DriftValue::Undefined);
                    self.assign_into(child, rest, op, value)?;
                }
                Ok(())
            }
            DriftValue::Array(arr) => {
                let idx = match seg {
                    PathSeg::Index(DriftValue::Number(n)) => {
                        if !n.is_finite() || *n < 0.0 || n.fract() != 0.0 {
                            return Err(RuntimeError::Range(format!("invalid array index {}", n)));
                        }
                        if *n >= MAX_ARRAY_LENGTH as f64 {
                            return Err(RuntimeError::Range(format!(
                                "array index {} exceeds maximum array length {}",
                                n, MAX_ARRAY_LENGTH
                            )));
                        }
                        *n as usize
                    }
                    PathSeg::Index(DriftValue::String(s)) => {
                        let parsed = s.parse::<usize>().map_err(|_| {
                            RuntimeError::Type("array index must be a numeric value".to_string())
                        })?;
                        if parsed >= MAX_ARRAY_LENGTH {
                            return Err(RuntimeError::Range(format!(
                                "array index {} exceeds maximum array length {}",
                                parsed, MAX_ARRAY_LENGTH
                            )));
                        }
                        parsed
                    }
                    PathSeg::Index(_) | PathSeg::Key(_) => {
                        return Err(RuntimeError::Type(
                            "cannot index array with non-numeric value".to_string(),
                        ));
                    }
                };
                if idx >= arr.len() {
                    arr.resize(idx + 1, DriftValue::Undefined);
                }
                if is_leaf {
                    let current = arr.get(idx).cloned().unwrap_or(DriftValue::Undefined);
                    let new_val = self.apply_compound_op(op, current, value)?;
                    arr[idx] = new_val;
                } else {
                    self.assign_into(&mut arr[idx], rest, op, value)?;
                }
                Ok(())
            }
            _ => Err(RuntimeError::Type(
                "cannot assign property on non-object non-array value".to_string(),
            )),
        }
    }

    fn call_function<'a>(
        &'a mut self,
        func: DriftValue,
        args: Vec<DriftValue>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = InterpretResult> + Send + 'a>> {
        let trace = self.trace;
        let trace_json = self.trace_json;
        let source = self.source.clone();
        let call_depth = self.call_depth;
        Box::pin(async move {
            match func {
                DriftValue::Function(f) => {
                    if call_depth >= MAX_CALL_DEPTH {
                        return Err(RuntimeError::Range(format!(
                            "maximum call stack depth ({}) exceeded",
                            MAX_CALL_DEPTH
                        )));
                    }
                    let next_depth = call_depth + 1;
                    let mut evaluated_args = Vec::with_capacity(f.params.len());
                    for (i, param) in f.params.iter().enumerate() {
                        let value = if i < args.len() {
                            args[i].clone()
                        } else if let Some(default_expr) = &param.default {
                            let mut default_interp = Interpreter::with_env(f.closure.clone())
                                .with_trace(trace)
                                .with_trace_json(trace_json)
                                .with_source(source.clone())
                                .with_depth(next_depth);
                            default_interp.eval_expr_inner(default_expr).await?
                        } else {
                            DriftValue::Undefined
                        };
                        evaluated_args.push((param.name.clone(), value));
                    }

                    if f.async_ {
                        let promise = PromiseHandle::new();
                        let promise_clone = promise.clone();
                        let body = f.body.clone();
                        let env = f.closure.clone();

                        tokio::spawn(async move {
                            let interp_env = env.child_scope();
                            for (name, value) in evaluated_args {
                                interp_env.define_let(name, value);
                            }
                            let mut interp = Interpreter::with_env(interp_env)
                                .with_trace(trace)
                                .with_trace_json(trace_json)
                                .with_source(source.clone())
                                .with_depth(next_depth);
                            let result = interp.evaluate(&body).await;
                            match result {
                                Ok(v) => promise_clone.resolve(v),
                                Err(RuntimeError::Return(v)) => promise_clone.resolve(v),
                                Err(RuntimeError::User(v)) => promise_clone.reject(v),
                                Err(e) => promise_clone
                                    .reject(DriftValue::String(Arc::new(e.to_string()))),
                            }
                        });

                        Ok(DriftValue::Promise(promise))
                    } else {
                        let func_env = f.closure.child_scope();
                        for (name, value) in evaluated_args {
                            func_env.define_let(name, value);
                        }
                        let mut func_interp = Interpreter::with_env(func_env)
                            .with_trace(trace)
                            .with_trace_json(trace_json)
                            .with_source(source.clone())
                            .with_depth(next_depth);
                        match func_interp.evaluate(&f.body).await {
                            Ok(v) => Ok(v),
                            Err(RuntimeError::Return(v)) => Ok(v),
                            Err(e) => Err(e),
                        }
                    }
                }
                DriftValue::NativeFunction(f) => {
                    let future = f(args);
                    Ok(future.await)
                }
                _ => Err(RuntimeError::Type("cannot call non-function value".to_string())),
            }
        })
    }

    pub fn register_native_fn(&self, name: String, func: NativeFn) {
        self.env.define_const(name, DriftValue::NativeFunction(func));
    }

    pub fn get_exported(&self, name: &str) -> Option<DriftValue> {
        self.env.get_exported(name)
    }

    pub fn get_all_exported(&self) -> HashMap<String, DriftValue> {
        self.env.get_all_exported()
    }
}

impl Default for Interpreter {
    fn default() -> Self {
        Self::new()
    }
}

fn stmt_display(stmt: &Stmt) -> String {
    match stmt {
        Stmt::VariableDecl { name, init, .. } => {
            if let Some(init) = init {
                format!("const {} = {};", name, expr_short(init))
            } else {
                format!("const {};", name)
            }
        }
        Stmt::FunctionDecl { name, async_, .. } => {
            let prefix = if *async_ { "async function" } else { "function" };
            format!("{} {}() {{ ... }}", prefix, name)
        }
        Stmt::Expr { expr, .. } => expr_short(expr),
        Stmt::Return { value: Some(expr), .. } => format!("return {};", expr_short(expr)),
        Stmt::Return { value: None, .. } => "return;".to_string(),
        Stmt::If { cond, .. } => format!("if ({}) {{ ... }}", expr_short(cond)),
        Stmt::While { cond, .. } => format!("while ({}) {{ ... }}", expr_short(cond)),
        Stmt::ForOf { var, iterable, .. } => {
            format!("for ({} of {}) {{ ... }}", stmt_display(var), expr_short(iterable))
        }
        Stmt::Block { .. } => "{ ... }".to_string(),
        Stmt::ExportDecl { decl, .. } => format!("export {}", stmt_display(decl)),
        Stmt::ImportDecl { source, .. } => {
            format!("import {{ ... }} from \"{}\";", source)
        }
        Stmt::Throw { value, .. } => format!("throw {};", expr_short(value)),
        Stmt::Try { .. } => "try {{ ... }}".to_string(),
        _ => format!("{:?}", stmt),
    }
}

/// A single step in an assignment target path, e.g. `.foo` (Key) or `[expr]`
/// (Index, with the index expression already evaluated).
enum PathSeg {
    Key(String),
    Index(DriftValue),
}

fn expr_short(expr: &Expr) -> String {
    match expr {
        Expr::String(s) => format!("\"{}\"", truncate(s, 40)),
        Expr::Number(n) => format!("{}", n),
        Expr::Bool(b) => format!("{}", b),
        Expr::Null => "null".to_string(),
        Expr::Ident(name) => name.clone(),
        Expr::Member { object, property } => format!("{}.{}", expr_short(object), property),
        Expr::Index { object, index } => format!("{}[{}]", expr_short(object), expr_short(index)),
        Expr::Call { callee, args } => {
            let callee_str = expr_short(callee);
            let args_str = match args.len() {
                0 => String::new(),
                1 => expr_short(&args[0]),
                _ => format!("{}, ...", expr_short(&args[0])),
            };
            format!("{}(", callee_str) + &args_str + ")"
        }
        Expr::Template(parts) => {
            let preview: String = parts
                .iter()
                .map(|p| match p {
                    TemplatePart::String(s) => s.clone(),
                    TemplatePart::Expr(e) => format!("${{{}}}", expr_short(e)),
                })
                .collect();
            format!("`{}`", truncate(&preview, 30))
        }
        Expr::Object(_) => "{ ... }".to_string(),
        Expr::Array(items) => {
            format!(
                "[{}]",
                match items.len() {
                    0 => String::new(),
                    1 => match &items[0] {
                        ArrayElement::Expr(e) => expr_short(e),
                        ArrayElement::Spread(e) => format!("...{}", expr_short(e)),
                    },
                    _ => match &items[0] {
                        ArrayElement::Expr(e) => format!("{}, ...", expr_short(e)),
                        ArrayElement::Spread(e) => format!("...{}, ...", expr_short(e)),
                    },
                }
            )
        }
        Expr::Binary { op, left, right } => {
            format!("{} {:?} {}", expr_short(left), op, expr_short(right))
        }
        Expr::Unary { op, operand } => {
            format!("{:?}{}", op, expr_short(operand))
        }
        Expr::Conditional { cond, then, else_ } => {
            format!("{} ? {} : {}", expr_short(cond), expr_short(then), expr_short(else_))
        }
        Expr::Assign { target, op, value } => {
            format!("{} {:?} {}", expr_short(target), op, expr_short(value))
        }
        Expr::Await(inner) => format!("await {}", expr_short(inner)),
        Expr::Lambda { .. } => "() => { ... }".to_string(),
        Expr::Regex { pattern, flags } => format!("/{}/{}", pattern, flags),
        Expr::Undefined => "undefined".to_string(),
    }
}

fn value_display(v: &DriftValue) -> String {
    match v {
        DriftValue::Null => "null".to_string(),
        DriftValue::Undefined => "undefined".to_string(),
        DriftValue::Bool(b) => b.to_string(),
        DriftValue::Number(n) => {
            if n.fract() == 0.0 {
                format!("{}", *n as i64)
            } else {
                format!("{}", n)
            }
        }
        DriftValue::String(s) => format!("\"{}\"", truncate(s, 60)),
        DriftValue::Array(arr) => format!("[{} items]", arr.len()),
        DriftValue::Object(obj) => format!("{{{} keys}}", obj.len()),
        DriftValue::Function(f) => {
            format!("function {}()", f.name.as_deref().unwrap_or("<anon>"))
        }
        DriftValue::NativeFunction(_) => "<native fn>".to_string(),
        DriftValue::Promise(_) => "<promise>".to_string(),
        DriftValue::Regex { pattern, flags } => format!("/{}/{}", pattern, flags),
    }
}

fn value_json(v: &DriftValue) -> String {
    match v {
        DriftValue::Null => "null".to_string(),
        DriftValue::Undefined => "\"<<undefined>>\"".to_string(),
        DriftValue::Bool(b) => b.to_string(),
        DriftValue::Number(n) => {
            if n.fract() == 0.0 && n.is_finite() {
                format!("{}", *n as i64)
            } else {
                format!("{}", n)
            }
        }
        DriftValue::String(s) => {
            let escaped = s
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t");
            format!("\"{}\"", escaped)
        }
        DriftValue::Array(arr) => {
            let items: Vec<String> = arr.iter().map(value_json).collect();
            format!("[{}]", items.join(", "))
        }
        DriftValue::Object(obj) => {
            let mut items: Vec<String> =
                obj.iter().map(|(k, v)| format!("\"{}\":{}", k, value_json(v))).collect();
            items.sort(); // stable key order
            format!("{{{}}}", items.join(", "))
        }
        DriftValue::Function(f) => {
            format!("\"[Function: {}]\"", f.name.as_deref().unwrap_or("anonymous"))
        }
        DriftValue::NativeFunction(_) => "\"[Function: native]\"".to_string(),
        DriftValue::Promise(_) => "\"[Promise]\"".to_string(),
        DriftValue::Regex { pattern, flags } => format!("\"/{}/{}\"", pattern, flags),
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        // Snap down to a char boundary so we never slice through a multibyte
        // UTF-8 scalar (which would panic on non-ASCII input).
        let end = (0..=max).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0);
        format!("{}...", &s[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ScriptParser;

    async fn run_script(source: &str) -> InterpretResult {
        let stmts = ScriptParser::new().parse(source).expect("parse failed");
        let mut interp = Interpreter::new();
        interp.evaluate(&stmts).await
    }

    #[tokio::test]
    async fn test_arithmetic_operations() {
        let result = run_script("1 + 2 * 3").await.unwrap();
        assert!(matches!(result, DriftValue::Number(7.0)));
    }

    #[tokio::test]
    async fn test_string_concatenation() {
        let result = run_script("'hello' + ' ' + 'world'").await.unwrap();
        if let DriftValue::String(s) = result {
            assert_eq!(*s, "hello world");
        } else {
            panic!("expected string");
        }
    }

    #[tokio::test]
    async fn test_logical_operations() {
        let result = run_script("true && false").await.unwrap();
        assert!(matches!(result, DriftValue::Bool(false)));
    }

    #[tokio::test]
    async fn test_comparison_operations() {
        let result = run_script("5 > 3").await.unwrap();
        assert!(matches!(result, DriftValue::Bool(true)));
    }

    #[tokio::test]
    async fn test_equality() {
        let result = run_script("null == null").await.unwrap();
        assert!(matches!(result, DriftValue::Bool(true)));
    }

    #[tokio::test]
    async fn test_strict_equality() {
        let result = run_script("5 === '5'").await.unwrap();
        assert!(matches!(result, DriftValue::Bool(false)));
    }

    #[tokio::test]
    async fn test_variable_declaration() {
        let result = run_script("const x = 42; x").await.unwrap();
        assert!(matches!(result, DriftValue::Number(42.0)));
    }

    #[tokio::test]
    async fn test_assignment() {
        let result = run_script("let x = 1; x += 2; x").await.unwrap();
        assert!(matches!(result, DriftValue::Number(3.0)));
    }

    #[tokio::test]
    async fn test_nested_member_assignment() {
        // Depth-2 member assignment must mutate the inner object, not the root.
        let result = run_script("const a = { b: { c: 1 } }; a.b.c = 5; a.b.c").await.unwrap();
        assert!(matches!(result, DriftValue::Number(5.0)), "got {:?}", result);
    }

    #[tokio::test]
    async fn test_nested_member_assignment_preserves_siblings() {
        let result =
            run_script("const a = { b: { c: 1, d: 2 } }; a.b.c = 9; a.b.d").await.unwrap();
        assert!(matches!(result, DriftValue::Number(2.0)), "sibling clobbered: {:?}", result);
    }

    #[tokio::test]
    async fn test_nested_array_index_assignment() {
        let result =
            run_script("const a = { items: [10, 20, 30] }; a.items[1] = 99; a.items[1]")
                .await
                .unwrap();
        assert!(matches!(result, DriftValue::Number(99.0)), "got {:?}", result);
    }

    #[tokio::test]
    async fn test_nested_compound_assignment() {
        let result = run_script("const a = { b: { c: 10 } }; a.b.c += 5; a.b.c").await.unwrap();
        assert!(matches!(result, DriftValue::Number(15.0)), "got {:?}", result);
    }

    #[tokio::test]
    async fn test_array_index_assignment_rejects_huge_index() {
        // A single out-of-range index assignment must NOT force a multi-GB
        // allocation; it must surface as a catchable RangeError instead of
        // OOM-aborting the process.
        let result = run_script("const a = []; a[100000000000] = 1; a").await;
        match result {
            Err(RuntimeError::Range(msg)) => assert!(msg.contains("maximum array length")),
            other => panic!("expected RangeError, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_array_index_assignment_allows_modest_growth() {
        let result = run_script("const a = []; a[5] = 42; a[5]").await.unwrap();
        assert!(matches!(result, DriftValue::Number(42.0)), "got {:?}", result);
    }

    #[tokio::test]
    async fn test_array_negative_index_read_is_undefined() {
        // A negative index must not alias element 0 via a saturating cast.
        let result = run_script("const a = [10, 20, 30]; a[-1]").await.unwrap();
        assert!(matches!(result, DriftValue::Undefined), "got {:?}", result);
    }

    #[tokio::test]
    async fn test_array_fractional_index_read_is_undefined() {
        // A fractional index must not truncate to an aliased element.
        let result = run_script("const a = [10, 20, 30]; a[1.9]").await.unwrap();
        assert!(matches!(result, DriftValue::Undefined), "got {:?}", result);
    }

    #[tokio::test]
    async fn test_array_negative_index_assignment_rejected() {
        let result = run_script("const a = [1, 2, 3]; a[-1] = 99; a").await;
        match result {
            Err(RuntimeError::Range(msg)) => assert!(msg.contains("invalid array index")),
            other => panic!("expected RangeError, got {:?}", other),
        }
    }

    // Run a script on a dedicated thread with a large stack. Recursion tests
    // need more than the ~2 MB the test harness gives each thread: at ~125 KB
    // of native stack per Drift frame, MAX_CALL_DEPTH (48) frames cost ~6 MB, so
    // the depth guard only fires before the native ceiling on a roomy stack.
    fn run_script_big_stack(source: &'static str) -> InterpretResult {
        std::thread::Builder::new()
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap()
                    .block_on(run_script(source))
            })
            .unwrap()
            .join()
            .unwrap()
    }

    #[test]
    fn test_unbounded_recursion_yields_range_error_not_crash() {
        // Infinite recursion must terminate with a catchable RangeError rather
        // than exhausting the native stack and SIGSEGV-ing the process.
        let result = run_script_big_stack("function f() { return f(); } f();");
        match result {
            Err(RuntimeError::Range(msg)) => assert!(msg.contains("call stack depth")),
            other => panic!("expected RangeError, got {:?}", other),
        }
    }

    #[test]
    fn test_bounded_recursion_still_works() {
        // Legitimate recursion within the depth limit must succeed. sum(40)
        // recurses 40 deep, below MAX_CALL_DEPTH (48); 40*41/2 == 820.
        let result = run_script_big_stack(
            "function sum(n) { if (n <= 0) { return 0; } return n + sum(n - 1); } sum(40)",
        )
        .unwrap();
        assert!(matches!(result, DriftValue::Number(820.0)), "got {:?}", result);
    }

    #[test]
    fn test_runtime_value_wrapping_via_literal_yields_range_error_not_crash() {
        // A flat-source loop that wraps a value in a new array each iteration
        // (`a = [a]`) builds an arbitrarily deep value that would overflow the
        // native stack on its next clone/drop. The depth guard must turn this
        // into a catchable RangeError. Run on a big stack so that, were the
        // guard absent, the crash would actually manifest here.
        let result = run_script_big_stack(
            "let a = []; let i = 0; while (i < 100000) { a = [a]; i = i + 1; } a",
        );
        match result {
            Err(RuntimeError::Range(msg)) => assert!(msg.contains("nesting depth")),
            other => panic!("expected RangeError, got {:?}", other),
        }
    }

    #[test]
    fn test_runtime_value_wrapping_via_index_assignment_yields_range_error() {
        // The same unbounded nesting is reachable through nested assignment
        // (`a[0] = a`), which routes through `assign_into` rather than an array
        // literal; it must also be bounded.
        let result = run_script_big_stack(
            "let a = []; let i = 0; while (i < 100000) { a[0] = a; i = i + 1; } a",
        );
        match result {
            Err(RuntimeError::Range(msg)) => assert!(msg.contains("nesting depth")),
            other => panic!("expected RangeError, got {:?}", other),
        }
    }

    #[tokio::test]
    async fn test_modestly_nested_value_still_builds() {
        // Nesting well within the cap must succeed unaffected.
        let result =
            run_script("let a = []; let i = 0; while (i < 32) { a = [a]; i = i + 1; } a").await;
        assert!(matches!(result, Ok(DriftValue::Array(_))), "got {:?}", result);
    }

    #[test]
    fn test_value_depth_exceeds_is_iterative_and_early_exits() {
        // Direct unit check: a flat-but-wide array has depth 1 (within limit);
        // a hand-built deep array trips the limit. The helper is iterative, so
        // it never overflows even on a value deeper than any native stack.
        let wide = DriftValue::Array(vec![DriftValue::Number(1.0); 10_000]);
        assert!(!value_depth_exceeds(&wide, MAX_VALUE_DEPTH));

        let mut deep = DriftValue::Null;
        for _ in 0..(MAX_VALUE_DEPTH + 10) {
            deep = DriftValue::Array(vec![deep]);
        }
        assert!(value_depth_exceeds(&deep, MAX_VALUE_DEPTH));
    }

    #[test]
    fn test_deep_flat_binary_chain_is_catchable_parse_error_not_crash() {
        // A long flat operator chain (`1+1+1+…`) uses no grouping tokens, so the
        // pre-parse grouping scan does not bound it; oxc builds it iteratively,
        // but our recursive lowering (and the interpreter's eval) would descend
        // one native frame per `+` and overflow the stack — an uncatchable abort.
        // The lowering-depth guard must turn this into a recoverable parse error.
        let mut src = String::from("let x = 1");
        for _ in 0..50_000 {
            src.push_str("+1");
        }
        src.push(';');
        let err = ScriptParser::new().parse(&src).expect_err("deep chain must be rejected");
        assert!(
            format!("{err:?}").contains("NestingTooDeep"),
            "expected NestingTooDeep, got {err:?}"
        );
    }

    #[test]
    fn test_deep_member_chain_is_catchable_parse_error_not_crash() {
        // The same unbounded-recursion vector via a flat member chain (`a.b.b.b…`),
        // which lowers through a different path but is bounded by the same guard.
        let mut src = String::from("let x = a");
        for _ in 0..50_000 {
            src.push_str(".b");
        }
        src.push(';');
        let err = ScriptParser::new().parse(&src).expect_err("deep chain must be rejected");
        assert!(
            format!("{err:?}").contains("NestingTooDeep"),
            "expected NestingTooDeep, got {err:?}"
        );
    }

    #[test]
    fn test_modest_flat_chain_still_evaluates() {
        // A chain well within the depth cap must still parse and evaluate. Eval
        // recurses one frame per level, so run it on the roomy worker stack the
        // runtime actually uses (the 2 MB default test stack is too small for
        // even modest expression-eval recursion — exactly why the runtime spawns
        // 16 MB workers). 1 + 1*100 == 101.
        let result = run_script_big_stack({
            // 100 `+1` terms appended to `1`.
            "let x = 1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1+1; x"
        })
        .unwrap();
        assert!(matches!(result, DriftValue::Number(101.0)), "got {result:?}");
    }

    #[tokio::test]
    async fn test_truncate_handles_non_ascii() {
        // `truncate` must not panic when the byte cut lands mid-multibyte char.
        let long = "你".repeat(50);
        let out = truncate(&long, 40);
        assert!(out.ends_with("..."));
        assert!(out.is_char_boundary(out.len() - 3));
    }

    #[tokio::test]
    async fn test_if_statement() {
        let result = run_script("if (true) { 1 } else { 2 }").await.unwrap();
        assert!(matches!(result, DriftValue::Number(1.0)));
    }

    #[tokio::test]
    async fn test_while_loop() {
        let result = run_script("let i = 0; while (i < 3) { i = i + 1; }; i").await.unwrap();
        assert!(matches!(result, DriftValue::Number(3.0)));
    }

    #[tokio::test]
    async fn test_for_of_loop() {
        let result = run_script("let sum = 0; for (const x of [1, 2, 3]) { sum = sum + x; }; sum")
            .await
            .unwrap();
        assert!(matches!(result, DriftValue::Number(6.0)));
    }

    #[tokio::test]
    async fn test_function_call() {
        let result = run_script("function add(a, b) { return a + b; } add(2, 3)").await.unwrap();
        assert!(matches!(result, DriftValue::Number(5.0)));
    }

    #[tokio::test]
    async fn test_closure() {
        let result = run_script(
            "function make_adder(x) { return function(y) { return x + y; }; } const add5 = make_adder(5); add5(3)",
        )
        .await
        .unwrap();
        assert!(matches!(result, DriftValue::Number(8.0)));
    }

    #[tokio::test]
    async fn test_arrow_function() {
        let result = run_script("const f = x => x * 2; f(5)").await.unwrap();
        assert!(matches!(result, DriftValue::Number(10.0)));
    }

    #[tokio::test]
    async fn test_array_literal() {
        let stmts = ScriptParser::new().parse("const arr = [1, 2, 3];").expect("parse failed");
        let mut interp = Interpreter::new();
        interp.evaluate(&stmts).await.unwrap();
        let arr = interp.env().get("arr").unwrap();
        assert!(matches!(arr, DriftValue::Array(_)));
    }

    #[tokio::test]
    async fn test_object_literal() {
        let result = run_script("({ a: 1, b: 2 }).a").await.unwrap();
        assert!(matches!(result, DriftValue::Number(1.0)));
    }

    #[tokio::test]
    async fn test_template_literal() {
        let result = run_script("const name = 'world'; `Hello ${name}!`").await.unwrap();
        if let DriftValue::String(s) = result {
            assert_eq!(*s, "Hello world!");
        } else {
            panic!("expected string");
        }
    }

    #[tokio::test]
    async fn test_conditional_expression() {
        let result = run_script("true ? 'yes' : 'no'").await.unwrap();
        if let DriftValue::String(s) = result {
            assert_eq!(*s, "yes");
        } else {
            panic!("expected string");
        }
    }

    #[tokio::test]
    async fn test_try_catch() {
        let result = run_script("try { throw 'error'; } catch (e) { e }").await.unwrap();
        if let DriftValue::String(s) = result {
            assert_eq!(*s, "error");
        } else {
            panic!("expected string");
        }
    }

    #[tokio::test]
    async fn test_unary_not() {
        let result = run_script("!true").await.unwrap();
        assert!(matches!(result, DriftValue::Bool(false)));
    }

    #[tokio::test]
    async fn test_typeof() {
        let result = run_script("typeof 42").await.unwrap();
        if let DriftValue::String(s) = result {
            assert_eq!(*s, "number");
        } else {
            panic!("expected string");
        }
    }

    #[tokio::test]
    async fn test_block_scope() {
        let result = run_script("const x = 1; { const x = 2; }; x").await.unwrap();
        assert!(matches!(result, DriftValue::Number(1.0)));
    }

    #[tokio::test]
    async fn test_truthy_values() {
        let result = run_script("!!'hello'").await.unwrap();
        assert!(matches!(result, DriftValue::Bool(true)));
    }

    #[tokio::test]
    async fn test_falsy_values() {
        let result = run_script("!!0").await.unwrap();
        assert!(matches!(result, DriftValue::Bool(false)));
    }

    #[tokio::test]
    async fn test_nested_functions() {
        let result = run_script(
            "function outer() { function inner() { return 42; } return inner(); } outer()",
        )
        .await
        .unwrap();
        assert!(matches!(result, DriftValue::Number(42.0)));
    }

    #[tokio::test]
    async fn test_reference_error() {
        let result = run_script("undefined_variable").await;
        assert!(matches!(result, Err(RuntimeError::Reference(_))));
    }

    #[tokio::test]
    async fn test_type_error_add() {
        let result = run_script("null + 1").await;
        assert!(matches!(result, Err(RuntimeError::Type(_))));
    }

    // ── VM integration tests ──

    fn run_script_vm(source: &str) -> InterpretResult {
        let stmts = ScriptParser::new().parse(source).expect("parse failed");
        let mut interp = Interpreter::new();
        interp.evaluate_vm(&stmts)
    }

    #[tokio::test]
    async fn test_vm_parity_arithmetic() {
        let scripts = ["1 + 2 * 3", "10 - 5 / 2", "3 ** 4"];
        for src in &scripts {
            let tree = run_script(src).await.unwrap();
            let vm = run_script_vm(src).unwrap();
            assert_eq!(tree, vm, "parity mismatch for: {src}");
        }
    }

    #[tokio::test]
    async fn test_vm_parity_strings() {
        let src = r#""hello" + " " + "world""#;
        let tree = run_script(src).await.unwrap();
        let vm = run_script_vm(src).unwrap();
        assert_eq!(tree, vm, "string parity mismatch");
    }

    #[tokio::test]
    async fn test_vm_parity_comparisons() {
        let src = "5 > 3 && 2 < 4";
        let tree = run_script(src).await.unwrap();
        let vm = run_script_vm(src).unwrap();
        assert_eq!(tree, vm, "comparison parity mismatch");
    }

    #[tokio::test]
    async fn test_vm_parity_if_else() {
        let src = "if (true) { 42; } else { 0; }";
        let tree = run_script(src).await.unwrap();
        let vm = run_script_vm(src).unwrap();
        assert_eq!(tree, vm, "if/else parity mismatch");
    }

    #[tokio::test]
    async fn test_vm_parity_while_loop() {
        let src = "let x = 0; while (x < 5) { x = x + 1; } x;";
        let tree = run_script(src).await.unwrap();
        let vm = run_script_vm(src).unwrap();
        assert_eq!(tree, vm, "while loop parity mismatch");
    }

    #[tokio::test]
    async fn test_vm_parity_array_object() {
        let src = "[1, 2, 3 + 4]";
        let tree = run_script(src).await.unwrap();
        let vm = run_script_vm(src).unwrap();
        assert_eq!(tree, vm, "array parity mismatch");
    }

    #[tokio::test]
    async fn test_vm_parity_const_decl() {
        let src = "const x = 100; x;";
        let tree = run_script(src).await.unwrap();
        let vm = run_script_vm(src).unwrap();
        assert_eq!(tree, vm, "const decl parity mismatch");
    }

    #[tokio::test]
    async fn test_vm_parity_template_literal() {
        let src = "const name = \"world\"; `hello ${name}`;";
        let tree = run_script(src).await.unwrap();
        let vm = run_script_vm(src).unwrap();
        assert_eq!(tree, vm, "template parity mismatch");
    }

    #[tokio::test]
    async fn test_vm_empty_object_literal_does_not_desync_stack() {
        // `{}` must push an empty object, not nothing. Binding it to a local and
        // reading the local back proves the value is on the stack (a missing
        // push would shift the binding and yield Undefined or a wrong value).
        let src = "const o = {}; o;";
        let tree = run_script(src).await.unwrap();
        let vm = run_script_vm(src).unwrap();
        assert_eq!(tree, vm, "empty object parity mismatch");
        assert!(matches!(vm, DriftValue::Object(_)), "expected empty object, got {vm:?}");

        // A binding after the empty object must still resolve correctly,
        // confirming the stack did not desync.
        let src2 = "const o = {}; const n = 7; n;";
        let tree2 = run_script(src2).await.unwrap();
        let vm2 = run_script_vm(src2).unwrap();
        assert_eq!(tree2, vm2);
        assert_eq!(vm2, DriftValue::Number(7.0));
    }

    #[tokio::test]
    async fn test_vm_delegate_async_function() {
        let src = "async function foo() { return 42; } foo();";
        // Async functions delegate to tree-walker; the VM will return via DelegateToTreeWalker
        let result = run_script_vm(src);
        assert!(result.is_ok(), "async delegate should succeed: {:?}", result);
        match result.unwrap() {
            DriftValue::Promise(_) => {} // async returns a promise
            other => panic!("expected Promise, got {other:?}"),
        }
    }
}
