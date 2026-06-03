//! HIR to bytecode compiler for Drift Script

use std::sync::Arc;

use thiserror::Error;

use crate::chunk::{
    BinaryOpCode, Chunk, Instruction, Local, OpCode, UnaryOpCode, UpvalueRef,
};
use crate::hir::*;
use crate::value::DriftValue;

#[derive(Error, Debug)]
pub enum CompileError {
    #[error("Too many locals in function (max 65535)")]
    TooManyLocals,

    #[error("Too many upvalues in function (max 65535)")]
    TooManyUpvalues,

    #[error("Too many constants in function (max 65535)")]
    TooManyConstants,

    #[error("Cannot return from top-level code")]
    TopLevelReturn,
}

pub struct Compiler {
    chunk: Chunk,
    locals: Vec<Local>,
    upvalues: Vec<UpvalueRef>,
    scope_depth: usize,
    is_function_body: bool,
    current_line: u32,
}

impl Compiler {
    pub fn new() -> Self {
        Self {
            chunk: Chunk::new(),
            locals: Vec::new(),
            upvalues: Vec::new(),
            scope_depth: 0,
            is_function_body: false,
            current_line: 1,
        }
    }

    fn new_for_function() -> Self {
        Self {
            chunk: Chunk::new(),
            locals: Vec::new(),
            upvalues: Vec::new(),
            scope_depth: 0,
            is_function_body: true,
            current_line: 1,
        }
    }

    // ── public entry point ──

    pub fn compile_module(mut self, stmts: &[Stmt]) -> Result<Chunk, CompileError> {
        self.emit_no_op(OpCode::ModuleInit);
        for (i, stmt) in stmts.iter().enumerate() {
            let is_last = i == stmts.len() - 1;
            self.compile_stmt_in_context(stmt, is_last)?;
        }
        self.emit_no_op(OpCode::Return);
        Ok(self.chunk)
    }

    fn compile_stmt_in_context(&mut self, stmt: &Stmt, _is_last: bool) -> Result<(), CompileError> {
        let _ = _is_last;
        self.compile_stmt(stmt)
    }

    // ── statements ──

    fn compile_block(&mut self, stmts: &[Stmt]) -> Result<(), CompileError> {
        for stmt in stmts {
            self.compile_stmt(stmt)?;
        }
        Ok(())
    }

    fn compile_stmt(&mut self, stmt: &Stmt) -> Result<(), CompileError> {
        match stmt {
            Stmt::VariableDecl { name, init, .. } => {
                if let Some(init_expr) = init {
                    self.compile_expr(init_expr)?;
                } else {
                    let idx = self.add_constant(DriftValue::Undefined);
                    self.emit(OpCode::PushConst, idx);
                }
                let slot = self.add_local(name.clone());
                self.emit(OpCode::StoreLocal, slot);
            }
            Stmt::FunctionDecl {
                name,
                async_,
                params,
                body,
                ..
            } => {
                let func_idx = self.compile_named_function(name, *async_, params, body)?;
                let slot = self.add_local(name.clone());
                self.emit(OpCode::NewFunction, func_idx);
                self.emit(OpCode::StoreLocal, slot);
            }
            Stmt::ExportDecl { decl, .. } => {
                self.compile_stmt(decl)?;
                match decl.as_ref() {
                    Stmt::VariableDecl { name, .. } | Stmt::FunctionDecl { name, .. } => {
                        if let Some(slot) = self.find_local(name) {
                            self.emit(OpCode::LoadLocal, slot);
                            let global_idx = self.add_global(name.clone());
                            self.emit(OpCode::StoreGlobal, global_idx);
                        }
                    }
                    _ => {}
                }
            }
            Stmt::ImportDecl { .. } | Stmt::ReExportDecl { .. } => {}
            Stmt::If {
                cond,
                then_branch,
                else_branch,
                ..
            } => {
                self.compile_expr(cond)?;
                let jump_to_else = self.emit_jump(OpCode::JumpIfFalse);
                self.compile_block(then_branch)?;
                if let Some(else_stmts) = else_branch {
                    let jump_to_end = self.emit_jump(OpCode::Jump);
                    self.patch_jump(jump_to_else);
                    self.compile_block(else_stmts)?;
                    self.patch_jump(jump_to_end);
                } else {
                    self.patch_jump(jump_to_else);
                }
            }
            Stmt::ForOf {
                var,
                iterable,
                body,
                ..
            } => {
                self.compile_for_of(var, iterable, body)?;
            }
            Stmt::While { cond, body, .. } => {
                let loop_start = self.current_offset();
                self.compile_expr(cond)?;
                let exit_jump = self.emit_jump(OpCode::JumpIfFalse);
                self.compile_block(body)?;
                self.emit_jump_back(OpCode::Jump, loop_start);
                self.patch_jump(exit_jump);
            }
            Stmt::Return { value, .. } => {
                self.compile_return(value.as_ref())?;
            }
            Stmt::Throw { value, .. } => {
                self.compile_expr(value)?;
                self.emit_no_op(OpCode::Throw);
            }
            Stmt::Try {
                body,
                catch_var,
                catch_body,
                finally,
                ..
            } => {
                self.compile_try(body, catch_var, catch_body, finally)?;
            }
            Stmt::Block { body, .. } => {
                self.begin_scope();
                self.compile_block(body)?;
                self.end_scope();
            }
            Stmt::Expr { expr, .. } => {
                self.compile_expr(expr)?;
            }
        }
        Ok(())
    }

    // ── expressions ──

    fn compile_expr(&mut self, expr: &Expr) -> Result<(), CompileError> {
        match expr {
            Expr::Number(n) => {
                let idx = self.add_constant(DriftValue::Number(*n));
                self.emit(OpCode::PushConst, idx);
            }
            Expr::String(s) => {
                let idx = self.add_constant(DriftValue::String(Arc::new(s.clone())));
                self.emit(OpCode::PushConst, idx);
            }
            Expr::Bool(b) => {
                let idx = self.add_constant(DriftValue::Bool(*b));
                self.emit(OpCode::PushConst, idx);
            }
            Expr::Null => {
                let idx = self.add_constant(DriftValue::Null);
                self.emit(OpCode::PushConst, idx);
            }
            Expr::Undefined => {
                let idx = self.add_constant(DriftValue::Undefined);
                self.emit(OpCode::PushConst, idx);
            }
            Expr::Ident(name) => {
                self.compile_ident(name)?;
            }
            Expr::Array(elements) => {
                let mut pending: u16 = 0;
                let mut has_base = false;
                for elem in elements {
                    match elem {
                        ArrayElement::Expr(e) => {
                            self.compile_expr(e)?;
                            pending += 1;
                        }
                        ArrayElement::Spread(e) => {
                            if pending > 0 {
                                self.emit(OpCode::NewArray, pending);
                                pending = 0;
                                if has_base {
                                    self.emit(OpCode::MergeArray, 0);
                                }
                                has_base = true;
                            }
                            self.compile_expr(e)?;
                            if has_base {
                                self.emit(OpCode::MergeArray, 0);
                            }
                            has_base = true;
                        }
                    }
                }
                if pending > 0 {
                    self.emit(OpCode::NewArray, pending);
                    if has_base {
                        self.emit(OpCode::MergeArray, 0);
                    }
                }
            }
            Expr::Object(properties) => {
                let mut pending_pairs: u16 = 0;
                let mut has_base = false;
                for prop in properties {
                    match prop {
                        ObjectProperty::KeyValue(key, value) => {
                            let idx = self.add_constant(DriftValue::String(Arc::new(key.clone())));
                            self.emit(OpCode::PushConst, idx);
                            self.compile_expr(value)?;
                            pending_pairs += 1;
                        }
                        ObjectProperty::Spread(expr) => {
                            if pending_pairs > 0 {
                                self.emit(OpCode::NewObject, pending_pairs);
                                pending_pairs = 0;
                                if has_base {
                                    self.emit(OpCode::MergeObject, 0);
                                }
                                has_base = true;
                            }
                            self.compile_expr(expr)?;
                            if has_base {
                                self.emit(OpCode::MergeObject, 0);
                            }
                            has_base = true;
                        }
                    }
                }
                if pending_pairs > 0 {
                    self.emit(OpCode::NewObject, pending_pairs);
                    if has_base {
                        self.emit(OpCode::MergeObject, 0);
                    }
                }
            }
            Expr::Lambda {
                async_,
                params,
                body,
            } => {
                self.compile_lambda(*async_, params, body)?;
            }
            Expr::Call { callee, args } => {
                self.compile_expr(callee)?;
                for arg in args {
                    self.compile_expr(arg)?;
                }
                self.emit(OpCode::Call, args.len() as u16);
            }
            Expr::Member { object, property } => {
                self.compile_expr(object)?;
                let idx = self.add_constant(DriftValue::String(Arc::new(property.clone())));
                self.emit(OpCode::GetMember, idx);
            }
            Expr::Index { object, index } => {
                self.compile_expr(object)?;
                self.compile_expr(index)?;
                self.emit_no_op(OpCode::GetIndex);
            }
            Expr::Unary { op, operand } => {
                self.compile_expr(operand)?;
                let sub_op = match op {
                    UnaryOp::Not => UnaryOpCode::Not,
                    UnaryOp::Negate => UnaryOpCode::Negate,
                    UnaryOp::Plus => UnaryOpCode::Plus,
                    UnaryOp::Typeof => UnaryOpCode::Typeof,
                };
                self.emit_sub_op(OpCode::UnaryOp, sub_op as u8);
            }
            Expr::Binary { op, left, right } => {
                match op {
                    BinaryOp::And => {
                        self.compile_expr(left)?;
                        self.emit_no_op(OpCode::Dup);
                        let end_jump = self.emit_jump(OpCode::JumpIfFalse);
                        self.emit_no_op(OpCode::Pop);
                        self.compile_expr(right)?;
                        self.patch_jump(end_jump);
                    }
                    BinaryOp::Or => {
                        self.compile_expr(left)?;
                        self.emit_no_op(OpCode::Dup);
                        let end_jump = self.emit_jump(OpCode::JumpIfTrue);
                        self.emit_no_op(OpCode::Pop);
                        self.compile_expr(right)?;
                        self.patch_jump(end_jump);
                    }
                    _ => {
                        self.compile_expr(left)?;
                        self.compile_expr(right)?;
                        let sub_op = Self::binary_op_code(op);
                        self.emit_sub_op(OpCode::BinaryOp, sub_op as u8);
                    }
                }
            }
            Expr::Conditional { cond, then, else_ } => {
                self.compile_expr(cond)?;
                let jump_to_else = self.emit_jump(OpCode::JumpIfFalse);
                self.compile_expr(then)?;
                let jump_to_end = self.emit_jump(OpCode::Jump);
                self.patch_jump(jump_to_else);
                self.compile_expr(else_)?;
                self.patch_jump(jump_to_end);
            }
            Expr::Assign { target, op, value } => {
                match op {
                    AssignOp::Eq => {
                        self.compile_expr(value)?;
                    }
                    _ => {
                        self.compile_expr(target)?;
                        self.compile_expr(value)?;
                        let sub_op = Self::assign_op_code(op);
                        self.emit_sub_op(OpCode::BinaryOp, sub_op as u8);
                    }
                }
                self.compile_assignment_target(target)?;
            }
            Expr::Await(_) => {
                self.emit_no_op(OpCode::Await);
            }
            Expr::Template(parts) => {
                self.compile_template(parts)?;
            }
            Expr::Regex { pattern, flags } => {
                let p_idx = self.add_constant(DriftValue::String(Arc::new(pattern.clone())));
                let f_idx = self.add_constant(DriftValue::String(Arc::new(flags.clone())));
                self.emit(OpCode::PushConst, p_idx);
                self.emit(OpCode::PushConst, f_idx);
                self.emit(OpCode::NewRegex, 0);
            }
        }
        Ok(())
    }

    // ── helpers ──

    fn compile_ident(&mut self, name: &str) -> Result<(), CompileError> {
        if let Some(slot) = self.find_local(name) {
            self.emit(OpCode::LoadLocal, slot);
            return Ok(());
        }

        if let Some(idx) = self.resolve_upvalue(name) {
            self.emit(OpCode::LoadUpvalue, idx);
            return Ok(());
        }

        let global_idx = self.add_global(name.to_string());
        self.emit(OpCode::LoadGlobal, global_idx);
        Ok(())
    }

    fn compile_assignment_target(&mut self, target: &Expr) -> Result<(), CompileError> {
        match target {
            Expr::Ident(name) => {
                self.emit_no_op(OpCode::Dup);
                if let Some(slot) = self.find_local(name) {
                    self.emit(OpCode::StoreLocal, slot);
                } else if let Some(idx) = self.find_upvalue(name) {
                    self.emit(OpCode::StoreUpvalue, idx);
                } else {
                    let global_idx = self.add_global(name.clone());
                    self.emit(OpCode::StoreGlobal, global_idx);
                }
            }
            Expr::Member { object, property } => {
                let stash = self.stash_slot();
                self.emit(OpCode::StoreLocal, stash);
                self.compile_expr(object)?;
                self.emit(OpCode::LoadLocal, stash);
                let idx = self.add_constant(DriftValue::String(Arc::new(property.clone())));
                self.emit(OpCode::SetMember, idx);
            }
            Expr::Index { object, index } => {
                let stash = self.stash_slot();
                self.emit(OpCode::StoreLocal, stash);
                self.compile_expr(object)?;
                self.compile_expr(index)?;
                self.emit(OpCode::LoadLocal, stash);
                self.emit_no_op(OpCode::SetIndex);
            }
            _ => {}
        }
        Ok(())
    }

    fn compile_return(&mut self, value: Option<&Expr>) -> Result<(), CompileError> {
        if !self.is_function_body {
            return Err(CompileError::TopLevelReturn);
        }
        if let Some(expr) = value {
            self.compile_expr(expr)?;
        } else {
            let idx = self.add_constant(DriftValue::Undefined);
            self.emit(OpCode::PushConst, idx);
        }
        self.emit_no_op(OpCode::Return);
        Ok(())
    }

    fn compile_named_function(
        &mut self,
        name: &str,
        async_: bool,
        params: &[Param],
        body: &[Stmt],
    ) -> Result<u16, CompileError> {
        let func_chunk = self.compile_function_body(async_, params, body)?;
        let mut meta = std::collections::HashMap::new();
        meta.insert("name".to_string(), DriftValue::String(Arc::new(name.to_string())));
        meta.insert("async".to_string(), DriftValue::Bool(async_));
        meta.insert("upvalue_count".to_string(), DriftValue::Number(0.0));
        meta.insert("arg_count".to_string(), DriftValue::Number(params.len() as f64));
        let chunk_data = self.encode_chunk(&func_chunk);
        meta.insert("__chunk_data".to_string(), chunk_data);
        Ok(self.add_constant(DriftValue::Object(meta)))
    }

    fn compile_lambda(
        &mut self,
        async_: bool,
        params: &[Param],
        body: &LambdaBody,
    ) -> Result<(), CompileError> {
        let body_stmts = match body {
            LambdaBody::Expr(e) => vec![Stmt::Return {
                value: Some(*e.clone()),
                span: Span::default(),
            }],
            LambdaBody::Block(stmts) => stmts.clone(),
        };

        let func_chunk = self.compile_function_body(async_, params, &body_stmts)?;

        let mut meta = std::collections::HashMap::new();
        meta.insert(
            "name".to_string(),
            DriftValue::String(Arc::new("<lambda>".to_string())),
        );
        meta.insert("async".to_string(), DriftValue::Bool(async_));
        meta.insert("upvalue_count".to_string(), DriftValue::Number(0.0));
        meta.insert("arg_count".to_string(), DriftValue::Number(params.len() as f64));
        let chunk_data = self.encode_chunk(&func_chunk);
        meta.insert("__chunk_data".to_string(), chunk_data);
        let func_idx = self.add_constant(DriftValue::Object(meta));
        self.emit(OpCode::NewLambda, func_idx);
        Ok(())
    }

    fn compile_function_body(
        &mut self,
        _async_: bool,
        params: &[Param],
        body: &[Stmt],
    ) -> Result<Chunk, CompileError> {
        let mut child = Compiler::new_for_function();
        child.chunk.arg_count = params.len() as u16;
        for param in params {
            child.add_local(param.name.clone());
        }
        child.compile_block(body)?;
        let undef_idx = child.add_constant(DriftValue::Undefined);
        child.emit(OpCode::PushConst, undef_idx);
        child.emit_no_op(OpCode::Return);
        Ok(child.chunk)
    }

    fn encode_chunk(&self, chunk: &Chunk) -> DriftValue {
        let mut hex = String::new();
        for inst in &chunk.code {
            use std::fmt::Write;
            let _ = write!(hex, "{:08x}", inst.0);
        }
        hex.push(':');
        hex.push_str(&chunk.constants.len().to_string());
        hex.push(':');
        hex.push_str(&chunk.local_count.to_string());
        hex.push(':');
        hex.push_str(&chunk.upvalue_count.to_string());
        hex.push(':');
        hex.push_str(&chunk.arg_count.to_string());
        DriftValue::String(Arc::new(hex))
    }

    fn compile_for_of(
        &mut self,
        var: &Stmt,
        iterable: &Expr,
        body: &[Stmt],
    ) -> Result<(), CompileError> {
        let var_name = match var {
            Stmt::VariableDecl { name, .. } => name.clone(),
            _ => return Ok(()),
        };

        self.compile_expr(iterable)?;
        let arr_slot = self.add_local(format!("__arr_{}", var_name));
        self.emit(OpCode::StoreLocal, arr_slot);

        let zero_idx = self.add_constant(DriftValue::Number(0.0));
        self.emit(OpCode::PushConst, zero_idx);
        let idx_slot = self.add_local(format!("__idx_{}", var_name));
        self.emit(OpCode::StoreLocal, idx_slot);

        let loop_start = self.current_offset();

        // Get arr[idx]
        self.emit(OpCode::LoadLocal, arr_slot);
        self.emit(OpCode::LoadLocal, idx_slot);
        self.emit_no_op(OpCode::GetIndex);
        // Compare to Undefined (out of bounds)
        let undef_idx = self.add_constant(DriftValue::Undefined);
        self.emit(OpCode::PushConst, undef_idx);
        self.emit_sub_op(OpCode::BinaryOp, BinaryOpCode::StrictEq as u8);
        let exit_jump = self.emit_jump(OpCode::JumpIfTrue);

        // Re-compute arr[idx] for loop body
        self.emit(OpCode::LoadLocal, arr_slot);
        self.emit(OpCode::LoadLocal, idx_slot);
        self.emit_no_op(OpCode::GetIndex);
        self.emit_no_op(OpCode::Dup);
        let loop_var_slot = self.add_local(var_name.clone());
        self.emit(OpCode::StoreLocal, loop_var_slot);

        self.begin_scope();
        self.compile_block(body)?;
        self.end_scope();

        self.pop_local(); // loop_var
        // idx += 1
        self.emit(OpCode::LoadLocal, idx_slot);
        let one_idx = self.add_constant(DriftValue::Number(1.0));
        self.emit(OpCode::PushConst, one_idx);
        self.emit_sub_op(OpCode::BinaryOp, BinaryOpCode::Add as u8);
        self.emit(OpCode::StoreLocal, idx_slot);
        self.emit_jump_back(OpCode::Jump, loop_start);
        self.patch_jump(exit_jump);
        self.pop_local(); // idx
        self.pop_local(); // arr
        Ok(())
    }

    fn compile_try(
        &mut self,
        body: &[Stmt],
        catch_var: &Option<String>,
        catch_body: &Option<Vec<Stmt>>,
        finally: &Option<Vec<Stmt>>,
    ) -> Result<(), CompileError> {
        let has_handler = catch_body.is_some();

        if has_handler {
            // Phase 5a: simplified try/catch — compile try body normally,
            // defer actual exception handling to runtime via TryPush/TryPop
            let try_push_site = self.current_offset();
            let zero_idx = self.add_constant(DriftValue::Number(0.0));
            self.emit(OpCode::PushConst, zero_idx);

            self.compile_block(body)?;

            let jump_past_handler = self.emit_jump(OpCode::Jump);
            self.emit_no_op(OpCode::TryPop);

            let catch_start = self.current_offset();
            // Patch TryPush-like behavior (will be handled by VM at runtime)
            // For now, patch the initial placeholder
            let delta = catch_start as i16 - try_push_site as i16 - 1;
            let inst = &mut self.chunk.code[try_push_site];
            *inst = Instruction::new_jump(OpCode::PushConst, delta);

            // Catch: error value is on stack
            if let Some(_var_name) = catch_var {
                self.emit_no_op(OpCode::Dup);
            }

            if let Some(catch_stmts) = catch_body {
                self.compile_block(catch_stmts)?;
            }

            self.patch_jump(jump_past_handler);

            if let Some(finally_stmts) = finally {
                self.compile_block(finally_stmts)?;
            }
        } else {
            self.compile_block(body)?;
            if let Some(finally_stmts) = finally {
                self.compile_block(finally_stmts)?;
            }
        }

        Ok(())
    }

    fn compile_template(&mut self, parts: &[TemplatePart]) -> Result<(), CompileError> {
        let mut first = true;
        for part in parts {
            match part {
                TemplatePart::String(s) => {
                    let idx = self.add_constant(DriftValue::String(Arc::new(s.clone())));
                    self.emit(OpCode::PushConst, idx);
                }
                TemplatePart::Expr(e) => {
                    self.compile_expr(e)?;
                }
            }
            if !first {
                self.emit_sub_op(OpCode::BinaryOp, BinaryOpCode::Add as u8);
            }
            first = false;
        }
        Ok(())
    }

    // ── scope / local management ──

    fn begin_scope(&mut self) {
        self.scope_depth += 1;
    }

    fn end_scope(&mut self) {
        self.scope_depth -= 1;
        while self
            .locals
            .last()
            .is_some_and(|l| l.depth > self.scope_depth)
        {
            let local = self.locals.pop().unwrap();
            if local.captured {
                self.emit_no_op(OpCode::CloseUpvalue);
            } else {
                self.emit_no_op(OpCode::Pop);
            }
        }
    }

    fn add_local(&mut self, name: String) -> u16 {
        let slot = self.locals.len() as u16;
        self.locals.push(Local {
            name,
            depth: self.scope_depth,
            captured: false,
        });
        self.chunk.local_count = self.chunk.local_count.max(slot + 1);
        slot
    }

    fn pop_local(&mut self) {
        if let Some(local) = self.locals.pop() {
            if local.captured {
                self.emit_no_op(OpCode::CloseUpvalue);
            } else {
                self.emit_no_op(OpCode::Pop);
            }
        }
    }

    fn find_local(&self, name: &str) -> Option<u16> {
        for (i, local) in self.locals.iter().enumerate().rev() {
            if local.name == name {
                return Some(i as u16);
            }
        }
        None
    }

    fn find_upvalue(&self, name: &str) -> Option<u16> {
        for (i, uv) in self.upvalues.iter().enumerate() {
            let uv_name = self.get_upvalue_name(uv);
            if uv_name.as_deref() == Some(name) {
                return Some(i as u16);
            }
        }
        None
    }

    fn get_upvalue_name(&self, uv: &UpvalueRef) -> Option<String> {
        // Phase 5a: no enclosing chain, upvalues only from parameters.
        // This is resolved at runtime by the VM.
        let _ = uv;
        None
    }

    fn resolve_upvalue(&mut self, name: &str) -> Option<u16> {
        // Phase 5a: upvalue resolution deferred to VM runtime.
        // For now, all external variables are treated as globals.
        let _ = name;
        None
    }

    #[allow(dead_code)]
    fn add_upvalue(&mut self, index: u16, is_local: bool) -> u16 {
        for (i, uv) in self.upvalues.iter().enumerate() {
            if uv.index == index && uv.is_local == is_local {
                return i as u16;
            }
        }
        let idx = self.upvalues.len() as u16;
        self.upvalues.push(UpvalueRef { index, is_local });
        self.chunk.upvalue_count = self.chunk.upvalue_count.max(idx + 1);
        idx
    }

    fn stash_slot(&self) -> u16 {
        self.chunk.local_count
    }

    // ── low-level emit ──

    fn emit_no_op(&mut self, op: OpCode) {
        self.chunk
            .write(Instruction::new_no_op(op), self.current_line);
    }

    fn emit(&mut self, op: OpCode, operand: u16) {
        self.chunk
            .write(Instruction::new_with_u16(op, operand), self.current_line);
    }

    fn emit_sub_op(&mut self, op: OpCode, sub_op: u8) {
        self.chunk
            .write(Instruction::new(op, 0, sub_op), self.current_line);
    }

    fn emit_jump(&mut self, op: OpCode) -> usize {
        self.chunk
            .write(Instruction::new_jump(op, 0), self.current_line);
        self.chunk.code.len() - 1
    }

    fn emit_jump_back(&mut self, op: OpCode, target: usize) {
        let offset = self.current_offset();
        let delta = target as i16 - offset as i16 - 1;
        self.chunk
            .write(Instruction::new_jump(op, delta), self.current_line);
    }

    fn patch_jump(&mut self, jump_site: usize) {
        self.chunk.patch_jump(jump_site);
    }

    fn current_offset(&self) -> usize {
        self.chunk.code.len()
    }

    fn add_constant(&mut self, value: DriftValue) -> u16 {
        self.chunk.add_constant(value)
    }

    fn add_global(&mut self, name: String) -> u16 {
        self.chunk.add_global(name)
    }

    fn binary_op_code(op: &BinaryOp) -> BinaryOpCode {
        match op {
            BinaryOp::Eq => BinaryOpCode::Eq,
            BinaryOp::NotEq => BinaryOpCode::NotEq,
            BinaryOp::StrictEq => BinaryOpCode::StrictEq,
            BinaryOp::StrictNotEq => BinaryOpCode::StrictNotEq,
            BinaryOp::Lt => BinaryOpCode::Lt,
            BinaryOp::Gt => BinaryOpCode::Gt,
            BinaryOp::Lte => BinaryOpCode::Lte,
            BinaryOp::Gte => BinaryOpCode::Gte,
            BinaryOp::Add => BinaryOpCode::Add,
            BinaryOp::Sub => BinaryOpCode::Sub,
            BinaryOp::Mul => BinaryOpCode::Mul,
            BinaryOp::Div => BinaryOpCode::Div,
            BinaryOp::Rem => BinaryOpCode::Rem,
            BinaryOp::Pow => BinaryOpCode::Pow,
            BinaryOp::And => BinaryOpCode::And,
            BinaryOp::Or => BinaryOpCode::Or,
        }
    }

    fn assign_op_code(op: &AssignOp) -> BinaryOpCode {
        match op {
            AssignOp::Eq => unreachable!(),
            AssignOp::AddEq => BinaryOpCode::Add,
            AssignOp::SubEq => BinaryOpCode::Sub,
            AssignOp::MulEq => BinaryOpCode::Mul,
            AssignOp::DivEq => BinaryOpCode::Div,
            AssignOp::PowEq => BinaryOpCode::Pow,
        }
    }
}

impl Default for Compiler {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ScriptParser;

    fn compile(source: &str) -> Result<Chunk, CompileError> {
        let stmts = ScriptParser::new().parse(source).expect("parse failed");
        Compiler::new().compile_module(&stmts)
    }

    #[test]
    fn test_compile_literal() {
        let chunk = compile("42;").unwrap();
        assert!(chunk.code.len() >= 3);
    }

    #[test]
    fn test_compile_variable_decl() {
        let chunk = compile("const x = 42;").unwrap();
        assert!(chunk.code.len() >= 4);
        assert!(chunk.constants.iter().any(|c| matches!(c, DriftValue::Number(42.0))));
    }

    #[test]
    fn test_compile_binary_expr() {
        let chunk = compile("1 + 2;").unwrap();
        let has_binary = chunk.code.iter().any(|inst| {
            inst.opcode() == OpCode::BinaryOp && inst.sub_op() == BinaryOpCode::Add as u8
        });
        assert!(has_binary);
    }

    #[test]
    fn test_compile_if_stmt() {
        let chunk = compile("if (true) { 1; } else { 2; }").unwrap();
        let has_jump_false = chunk
            .code
            .iter()
            .any(|inst| inst.opcode() == OpCode::JumpIfFalse);
        assert!(has_jump_false);
    }

    #[test]
    fn test_compile_while_loop() {
        let chunk = compile("while (true) { 1; }").unwrap();
        let has_jump = chunk.code.iter().any(|inst| inst.opcode() == OpCode::Jump);
        let has_jump_false = chunk
            .code
            .iter()
            .any(|inst| inst.opcode() == OpCode::JumpIfFalse);
        assert!(has_jump);
        assert!(has_jump_false);
    }

    #[test]
    fn test_compile_function() {
        let chunk = compile("function add(a, b) { return a + b; }").unwrap();
        let has_new_func = chunk
            .code
            .iter()
            .any(|inst| inst.opcode() == OpCode::NewFunction);
        assert!(has_new_func);
    }

    #[test]
    fn test_compile_return_error() {
        // Parser rejects top-level return in module mode
        let result = ScriptParser::new().parse("return 42;");
        assert!(result.is_err());
    }

    #[test]
    fn test_compile_object_literal() {
        let chunk = compile("({ a: 1, b: 2 });").unwrap();
        let has_new_obj = chunk
            .code
            .iter()
            .any(|inst| inst.opcode() == OpCode::NewObject);
        assert!(has_new_obj);
    }

    #[test]
    fn test_compile_array_literal() {
        let chunk = compile("[1, 2, 3];").unwrap();
        let has_new_arr = chunk
            .code
            .iter()
            .any(|inst| inst.opcode() == OpCode::NewArray);
        assert!(has_new_arr);
    }
}
