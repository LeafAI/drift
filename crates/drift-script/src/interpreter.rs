//! Drift Script interpreter

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use thiserror::Error;

use crate::environment::Environment;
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

type EvalExprFuture = Pin<Box<dyn Future<Output = InterpretResult> + Send>>;
type EvalStmtFuture = Pin<Box<dyn Future<Output = InterpretResult> + Send>>;

pub struct Interpreter {
    env: Arc<Environment>,
}

impl Interpreter {
    pub fn new() -> Self {
        Self::with_env(Arc::new(Environment::new()))
    }

    pub fn with_env(env: Arc<Environment>) -> Self {
        Self { env }
    }

    pub fn env(&self) -> Arc<Environment> {
        self.env.clone()
    }

    pub async fn evaluate(&mut self, stmts: &[Stmt]) -> InterpretResult {
        let mut result = DriftValue::Undefined;
        for stmt in stmts {
            result = self.eval_stmt(stmt).await?;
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
        Box::pin(async move {
            let mut interp = Interpreter::with_env(env);
            interp.eval_stmt_inner(&stmt).await
        })
    }

    async fn eval_stmt_inner(&mut self, stmt: &Stmt) -> InterpretResult {
        match stmt {
            Stmt::VariableDecl {
                name,
                mutable,
                init,
                ..
            } => {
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
            Stmt::FunctionDecl {
                name,
                async_,
                params,
                body,
                ..
            } => {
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
                    && let Some(value) = self.env.get(name) {
                        self.env.mark_exported(name.clone(), value);
                } else if let Stmt::FunctionDecl { name, .. } = decl.as_ref()
                    && let Some(value) = self.env.get(name) {
                        self.env.mark_exported(name.clone(), value);
                } else if let Stmt::Expr { .. } = decl.as_ref() {
                    self.env.define_const("default".to_string(), result.clone());
                    self.env.mark_exported("default".to_string(), result.clone());
                }
                Ok(result)
            }
            Stmt::ImportDecl { .. } => Ok(DriftValue::Undefined),
            Stmt::ReExportDecl { .. } => Ok(DriftValue::Undefined),
            Stmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                let cond_value = self.eval_expr_inner(cond).await?;
                if cond_value.is_truthy() {
                    let then_env = self.env.child_scope();
                    let mut then_interp = Interpreter::with_env(then_env);
                    then_interp.evaluate(then_branch).await
                } else if let Some(else_branch) = else_branch {
                    let else_env = self.env.child_scope();
                    let mut else_interp = Interpreter::with_env(else_env);
                    else_interp.evaluate(else_branch).await
                } else {
                    Ok(DriftValue::Undefined)
                }
            }
            Stmt::ForOf {
                var,
                iterable,
                body,
                ..
            } => {
                let iterable_value = self.eval_expr_inner(iterable).await?;
                let items = match iterable_value {
                    DriftValue::Array(arr) => arr,
                    _ => {
                        return Err(RuntimeError::Type(
                            "cannot iterate over non-array value".to_string(),
                        ))
                    }
                };

                let mut result = DriftValue::Undefined;
                for item in items {
                    let loop_env = self.env.child_scope();
                    let mut loop_interp = Interpreter::with_env(loop_env);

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
                    let mut loop_interp = Interpreter::with_env(loop_env);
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
            Stmt::Try {
                body,
                catch_var,
                catch_body,
                finally,
                ..
            } => {
                let try_env = self.env.child_scope();
                let mut try_interp = Interpreter::with_env(try_env);
                let result = try_interp.evaluate(body).await;

                match result {
                    Ok(v) => {
                        if let Some(finally_stmts) = finally {
                            let finally_env = self.env.child_scope();
                            let mut finally_interp = Interpreter::with_env(finally_env);
                            finally_interp.evaluate(finally_stmts).await?;
                        }
                        Ok(v)
                    }
                    Err(RuntimeError::Return(v)) => {
                        if let Some(finally_stmts) = finally {
                            let finally_env = self.env.child_scope();
                            let mut finally_interp = Interpreter::with_env(finally_env);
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
                            let mut catch_interp = Interpreter::with_env(catch_env);
                            let catch_result = catch_interp.evaluate(catch_body.as_ref().unwrap()).await?;
                            if let Some(finally_stmts) = finally {
                                let finally_env = self.env.child_scope();
                                let mut finally_interp = Interpreter::with_env(finally_env);
                                finally_interp.evaluate(finally_stmts).await?;
                            }
                            Ok(catch_result)
                        } else {
                            if let Some(finally_stmts) = finally {
                                let finally_env = self.env.child_scope();
                                let mut finally_interp = Interpreter::with_env(finally_env);
                                finally_interp.evaluate(finally_stmts).await?;
                            }
                            Err(e)
                        }
                    }
                }
            }
            Stmt::Block { body, .. } => {
                let block_env = self.env.child_scope();
                let mut block_interp = Interpreter::with_env(block_env);
                block_interp.evaluate(body).await
            }
            Stmt::Expr { expr, .. } => self.eval_expr_inner(expr).await,
        }
    }

    fn eval_expr(&mut self, expr: &Expr) -> EvalExprFuture {
        let expr = expr.clone();
        let env = self.env.clone();
        Box::pin(async move {
            let mut interp = Interpreter::with_env(env);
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
            Expr::Ident(name) => self
                .env
                .get(name)
                .ok_or_else(|| RuntimeError::Reference(format!("{} is not defined", name))),
            Expr::Array(elements) => {
                let mut values = Vec::new();
                for elem in elements {
                    values.push(self.eval_expr(elem).await?);
                }
                Ok(DriftValue::Array(values))
            }
            Expr::Object(properties) => {
                let mut map = HashMap::new();
                for (key, value) in properties {
                    map.insert(key.clone(), self.eval_expr(value).await?);
                }
                Ok(DriftValue::Object(map))
            }
            Expr::Lambda {
                async_,
                params,
                body,
            } => {
                let body_stmts = match body {
                    LambdaBody::Expr(e) => vec![Stmt::Expr {
                        expr: *e.clone(),
                        span: Span::default(),
                    }],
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
                match obj_value {
                    DriftValue::Object(map) => Ok(map
                        .get(property)
                        .cloned()
                        .unwrap_or(DriftValue::Undefined)),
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
                        let idx = n as usize;
                        if idx < arr.len() {
                            Ok(arr[idx].clone())
                        } else {
                            Ok(DriftValue::Undefined)
                        }
                    }
                    _ => Err(RuntimeError::Type(
                        "cannot index non-array value".to_string(),
                    )),
                }
            }
            Expr::Unary { op, operand } => {
                let value = self.eval_expr(operand).await?;
                match op {
                    UnaryOp::Not => Ok(DriftValue::Bool(!value.is_truthy())),
                    UnaryOp::Negate => match value {
                        DriftValue::Number(n) => Ok(DriftValue::Number(-n)),
                        _ => Err(RuntimeError::Type(
                            "cannot negate non-number value".to_string(),
                        )),
                    },
                    UnaryOp::Plus => match value {
                        DriftValue::Number(n) => Ok(DriftValue::Number(n)),
                        _ => Err(RuntimeError::Type(
                            "cannot apply unary plus to non-number value".to_string(),
                        )),
                    },
                    UnaryOp::Typeof => Ok(DriftValue::String(Arc::new(value.type_name().to_string()))),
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
                    BinaryOp::StrictEq => Ok(DriftValue::Bool(Self::strict_eq(&left_value, &right_value))),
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
                let target_name = match target.as_ref() {
                    Expr::Ident(name) => name.clone(),
                    _ => {
                        return Err(RuntimeError::Syntax(
                            "invalid assignment target".to_string(),
                        ))
                    }
                };

                let final_value = match op {
                    AssignOp::Eq => value_result,
                    _ => {
                        let current = self
                            .env
                            .get(&target_name)
                            .ok_or_else(|| {
                                RuntimeError::Reference(format!(
                                    "{} is not defined",
                                    target_name
                                ))
                            })?;
                        match op {
                            AssignOp::AddEq => self.add_values(current, value_result)?,
                            AssignOp::SubEq => self.binary_num_op(current, value_result, |a, b| a - b)?,
                            AssignOp::MulEq => self.binary_num_op(current, value_result, |a, b| a * b)?,
                            AssignOp::DivEq => self.binary_num_op(current, value_result, |a, b| a / b)?,
                            AssignOp::PowEq => self.binary_num_op(current, value_result, |a, b| a.powf(b))?,
                            AssignOp::Eq => unreachable!(),
                        }
                    }
                };

                if !self.env.set(&target_name, final_value.clone()) {
                    return Err(RuntimeError::Reference(format!(
                        "cannot assign to {}",
                        target_name
                    )));
                }
                Ok(final_value)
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
        let a_num = a.to_number().ok_or_else(|| {
            RuntimeError::Type("cannot compare non-number values".to_string())
        })?;
        let b_num = b.to_number().ok_or_else(|| {
            RuntimeError::Type("cannot compare non-number values".to_string())
        })?;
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
            _ => Err(RuntimeError::Type(
                "cannot add non-number/string values".to_string(),
            )),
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

    fn call_function<'a>(
        &'a mut self,
        func: DriftValue,
        args: Vec<DriftValue>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = InterpretResult> + Send + 'a>> {
        Box::pin(async move {
            match func {
                DriftValue::Function(f) => {
                    let mut evaluated_args = Vec::with_capacity(f.params.len());
                    for (i, param) in f.params.iter().enumerate() {
                        let value = if i < args.len() {
                            args[i].clone()
                        } else if let Some(default_expr) = &param.default {
                            let mut default_interp = Interpreter::with_env(f.closure.clone());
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
                            let mut interp = Interpreter::with_env(interp_env);
                            let result = interp.evaluate(&body).await;
                            match result {
                                Ok(v) => promise_clone.resolve(v),
                                Err(RuntimeError::Return(v)) => promise_clone.resolve(v),
                                Err(RuntimeError::User(v)) => promise_clone.reject(v),
                                Err(e) => {
                                    promise_clone.reject(DriftValue::String(Arc::new(e.to_string())))
                                }
                            }
                        });

                        Ok(DriftValue::Promise(promise))
                    } else {
                        let func_env = f.closure.child_scope();
                        for (name, value) in evaluated_args {
                            func_env.define_let(name, value);
                        }
                        let mut func_interp = Interpreter::with_env(func_env);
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
                _ => Err(RuntimeError::Type(
                    "cannot call non-function value".to_string(),
                )),
            }
        })
    }

    pub fn register_native_fn(&self, name: String, func: NativeFn) {
        self.env
            .define_const(name, DriftValue::NativeFunction(func));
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
        let result = run_script("function add(a, b) { return a + b; } add(2, 3)")
            .await
            .unwrap();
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
        let result = run_script("({ a: 1, b: 2 }).a")
            .await
            .unwrap();
        assert!(matches!(result, DriftValue::Number(1.0)));
    }

    #[tokio::test]
    async fn test_template_literal() {
        let result = run_script("const name = 'world'; `Hello ${name}!`")
            .await
            .unwrap();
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
        let result = run_script(
            "try { throw 'error'; } catch (e) { e }",
        )
        .await
        .unwrap();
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
        let result = run_script("const x = 1; { const x = 2; }; x")
            .await
            .unwrap();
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
