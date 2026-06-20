//! Stack-based bytecode VM for Drift Script (Phase 5a: sync-only)

// `VmResult` is a control-flow signal that carries `DriftValue`s (Complete,
// Error) by value through the VM. Boxing it would ripple across every call
// site without benefit, so the large-Err lint is suppressed crate-locally here.
#![allow(clippy::result_large_err)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use crate::chunk::{
    BinaryOpCode, CallFrame, Chunk, DelegateToTreeWalkerData, Instruction, OpCode, UnaryOpCode,
    Upvalue, VmResult,
};
use crate::environment::Environment;
use crate::interpreter::{RuntimeError, valid_array_index};
use crate::value::{DriftFunction, DriftValue};

/// Stack slot for exception handler info
struct TryHandler {
    handler_ip: usize,
    frame_depth: usize,
    stack_depth: usize,
}

pub struct Vm {
    stack: Vec<DriftValue>,
    frames: Vec<CallFrame>,
    open_upvalues: HashMap<usize, Arc<Mutex<Upvalue>>>,
    globals: Arc<Environment>,
    try_handlers: Vec<TryHandler>,
}

impl Vm {
    pub fn new(globals: Arc<Environment>) -> Self {
        Self {
            stack: Vec::new(),
            frames: Vec::new(),
            open_upvalues: HashMap::new(),
            globals,
            try_handlers: Vec::new(),
        }
    }

    /// Run a compiled chunk. Returns the final value or a delegation request.
    pub fn run(&mut self, chunk: Arc<Chunk>) -> VmResult {
        // Push the initial frame
        self.frames.push(CallFrame::new(chunk, 0, Vec::new(), Some(self.globals.clone())));

        loop {
            if self.frames.is_empty() {
                return VmResult::Complete(self.stack.pop().unwrap_or(DriftValue::Undefined));
            }

            let ip = self.frames.last().unwrap().ip;
            let code_len = self.frames.last().unwrap().chunk.code.len();
            if ip >= code_len {
                return VmResult::Complete(self.stack.pop().unwrap_or(DriftValue::Undefined));
            }

            let chunk = self.frames.last().unwrap().chunk.clone();
            let inst = chunk.code[ip];

            // Advance IP before executing (so jumps can overwrite)
            self.frames.last_mut().unwrap().ip = ip + 1;

            match inst.opcode() {
                OpCode::PushConst => {
                    let idx = inst.operand() as usize;
                    let val = chunk.constants.get(idx).cloned();
                    self.stack.push(val.unwrap_or(DriftValue::Undefined));
                }
                OpCode::Pop => {
                    self.stack.pop();
                }
                OpCode::Dup => {
                    if let Some(top) = self.stack.last() {
                        self.stack.push(top.clone());
                    }
                }
                OpCode::LoadLocal => {
                    let slot = inst.operand() as usize;
                    let addr = self.frames.last().unwrap().stack_start + slot;
                    let val = self.stack.get(addr).cloned().unwrap_or(DriftValue::Undefined);
                    self.stack.push(val);
                }
                OpCode::StoreLocal => {
                    let slot = inst.operand() as usize;
                    let addr = self.frames.last().unwrap().stack_start + slot;
                    let val = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    if addr < self.stack.len() {
                        self.stack[addr] = val;
                    } else {
                        // Resize stack if needed
                        while self.stack.len() <= addr {
                            self.stack.push(DriftValue::Undefined);
                        }
                        self.stack[addr] = val;
                    }
                }
                OpCode::LoadUpvalue => {
                    let idx = inst.operand() as usize;
                    if let Some(upvalue_arc) = self.frames.last().unwrap().upvalues.get(idx) {
                        let upvalue = upvalue_arc.lock().unwrap();
                        let val = match &*upvalue {
                            Upvalue::Open(slot) => {
                                self.stack.get(*slot).cloned().unwrap_or(DriftValue::Undefined)
                            }
                            Upvalue::Closed(v) => v.clone(),
                        };
                        drop(upvalue);
                        self.stack.push(val);
                    } else {
                        self.stack.push(DriftValue::Undefined);
                    }
                }
                OpCode::StoreUpvalue => {
                    let idx = inst.operand() as usize;
                    let val = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    if let Some(upvalue_arc) = self.frames.last().unwrap().upvalues.get(idx) {
                        let mut upvalue = upvalue_arc.lock().unwrap();
                        match &mut *upvalue {
                            Upvalue::Open(slot) => {
                                if *slot < self.stack.len() {
                                    self.stack[*slot] = val;
                                }
                            }
                            Upvalue::Closed(v) => *v = val,
                        }
                    }
                }
                OpCode::CloseUpvalue => {
                    self.close_upvalues_for_frame();
                }
                OpCode::LoadGlobal => {
                    let idx = inst.operand() as usize;
                    let name = chunk.globals.get(idx).cloned();
                    let env = self.frames.last().unwrap().closure_env.clone();
                    let val = name.and_then(|n| env.as_ref().and_then(|e| e.get(&n)));
                    self.stack.push(val.unwrap_or(DriftValue::Undefined));
                }
                OpCode::StoreGlobal => {
                    let idx = inst.operand() as usize;
                    let name = chunk.globals.get(idx).cloned();
                    let val = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    if let (Some(name), Some(env)) =
                        (&name, &self.frames.last().unwrap().closure_env)
                    {
                        env.set(name, val);
                    }
                }
                OpCode::Jump => {
                    let offset = inst.operand_signed() as isize;
                    let new_ip = (ip as isize + 1 + offset) as usize;
                    self.frames.last_mut().unwrap().ip = new_ip;
                }
                OpCode::JumpIfFalse => {
                    let val = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    if !val.is_truthy() {
                        let offset = inst.operand_signed() as isize;
                        let new_ip = (ip as isize + 1 + offset) as usize;
                        self.frames.last_mut().unwrap().ip = new_ip;
                    }
                }
                OpCode::JumpIfTrue => {
                    let val = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    if val.is_truthy() {
                        let offset = inst.operand_signed() as isize;
                        let new_ip = (ip as isize + 1 + offset) as usize;
                        self.frames.last_mut().unwrap().ip = new_ip;
                    }
                }
                OpCode::Call => {
                    let arg_count = inst.operand() as usize;
                    let result = self.handle_call(arg_count);
                    match result {
                        Ok(()) => {}
                        Err(delegate) => return delegate,
                    }
                }
                OpCode::Return => {
                    let result = self.handle_return();
                    match result {
                        Ok(Some(vm_result)) => return vm_result,
                        Ok(None) => {} // continue with caller frame
                        Err(delegate) => return delegate,
                    }
                }
                OpCode::Throw => {
                    let error_val = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    return self.handle_throw(error_val);
                }
                OpCode::TryPush => {
                    let handler_offset = inst.operand_signed() as isize;
                    let handler_ip = if handler_offset == 0 {
                        // Pop a runtime-determined handler address from stack
                        // In Phase 5a, we use a simplified model
                        self.current_ip()
                    } else {
                        (ip as isize + 1 + handler_offset) as usize
                    };
                    self.try_handlers.push(TryHandler {
                        handler_ip,
                        frame_depth: self.frames.len(),
                        stack_depth: self.stack.len(),
                    });
                }
                OpCode::TryPop => {
                    self.try_handlers.pop();
                }
                OpCode::BinaryOp => {
                    let sub_op = inst.sub_op();
                    let result = self.handle_binary_op(sub_op);
                    if let Err(e) = result {
                        return VmResult::Error(e);
                    }
                }
                OpCode::UnaryOp => {
                    let sub_op = inst.sub_op();
                    let result = self.handle_unary_op(sub_op);
                    if let Err(e) = result {
                        return VmResult::Error(e);
                    }
                }
                OpCode::NewArray => {
                    let count = inst.operand() as usize;
                    let start = self.stack.len() - count;
                    let items: Vec<DriftValue> = self.stack.drain(start..).collect();
                    self.stack.push(DriftValue::Array(items));
                }
                OpCode::NewObject => {
                    let count = inst.operand() as usize;
                    let start = self.stack.len() - count * 2;
                    let entries: Vec<DriftValue> = self.stack.drain(start..).collect();
                    let mut map = HashMap::new();
                    for chunk in entries.chunks(2) {
                        if chunk.len() == 2 {
                            let key = chunk[0].to_string_value();
                            let val = chunk[1].clone();
                            map.insert(key, val);
                        }
                    }
                    self.stack.push(DriftValue::Object(map));
                }
                OpCode::MergeObject => {
                    let source = self.stack.pop().unwrap_or(DriftValue::Null);
                    let mut base = self.stack.pop().unwrap_or(DriftValue::Null);
                    if let (DriftValue::Object(base_map), DriftValue::Object(source_map)) =
                        (&mut base, &source)
                    {
                        for (k, v) in source_map {
                            base_map.insert(k.clone(), v.clone());
                        }
                    }
                    self.stack.push(base);
                }
                OpCode::MergeArray => {
                    let source = self.stack.pop().unwrap_or(DriftValue::Null);
                    let base = self.stack.pop().unwrap_or(DriftValue::Null);
                    let merged = match (base, source) {
                        (DriftValue::Array(mut base_arr), DriftValue::Array(source_arr)) => {
                            base_arr.extend(source_arr);
                            DriftValue::Array(base_arr)
                        }
                        (base_val, _) => base_val,
                    };
                    self.stack.push(merged);
                }
                OpCode::NewRegex => {
                    let flags = self.stack.pop().unwrap_or(DriftValue::Null).to_string_value();
                    let pattern = self.stack.pop().unwrap_or(DriftValue::Null).to_string_value();
                    self.stack.push(DriftValue::Regex { pattern, flags });
                }
                OpCode::GetMember => {
                    let idx = inst.operand() as usize;
                    let name_val = chunk.constants.get(idx).cloned();
                    let prop = name_val.as_ref().map(|v| v.to_string_value()).unwrap_or_default();
                    let obj = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    match obj {
                        DriftValue::Object(map) => {
                            let val = map.get(&prop).cloned().unwrap_or(DriftValue::Undefined);
                            self.stack.push(val);
                        }
                        _ => {
                            self.stack.push(DriftValue::Undefined);
                        }
                    }
                }
                OpCode::SetMember => {
                    let idx = inst.operand() as usize;
                    let name_val = chunk.constants.get(idx).cloned();
                    let prop = name_val.as_ref().map(|v| v.to_string_value()).unwrap_or_default();
                    let val = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    let obj = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    match obj {
                        DriftValue::Object(mut map) => {
                            map.insert(prop, val.clone());
                            self.stack.push(DriftValue::Object(map));
                            self.stack.push(val);
                        }
                        other => {
                            self.stack.push(other);
                            self.stack.push(val);
                        }
                    }
                }
                OpCode::GetIndex => {
                    let index = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    let obj = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    match (obj, index) {
                        (DriftValue::Array(arr), DriftValue::Number(n)) => {
                            let val = valid_array_index(n)
                                .and_then(|idx| arr.get(idx).cloned())
                                .unwrap_or(DriftValue::Undefined);
                            self.stack.push(val);
                        }
                        (_obj, DriftValue::Number(_)) => {
                            self.stack.push(DriftValue::Undefined);
                        }
                        _ => {
                            self.stack.push(DriftValue::Undefined);
                        }
                    }
                }
                OpCode::SetIndex => {
                    let val = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    let index = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    let obj = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    match (obj, index) {
                        (DriftValue::Array(mut arr), DriftValue::Number(n)) => {
                            let idx = match valid_array_index(n) {
                                Some(i) => i,
                                None => {
                                    return VmResult::Error(RuntimeError::Range(format!(
                                        "invalid or out-of-range array index {}",
                                        n
                                    )));
                                }
                            };
                            while arr.len() <= idx {
                                arr.push(DriftValue::Undefined);
                            }
                            arr[idx] = val.clone();
                            self.stack.push(DriftValue::Array(arr));
                            self.stack.push(val);
                        }
                        (other, _) => {
                            self.stack.push(other);
                            self.stack.push(val);
                        }
                    }
                }
                OpCode::NewFunction | OpCode::NewLambda => {
                    if let Err(delegate) = self.handle_new_closure(inst) {
                        return delegate;
                    }
                }
                OpCode::Await => {
                    let val = self.stack.pop().unwrap_or(DriftValue::Undefined);
                    match val {
                        DriftValue::Promise(handle) => {
                            if handle.is_pending() {
                                let handle_clone = handle.clone();
                                self.stack.push(DriftValue::Promise(handle));
                                return VmResult::Complete(DriftValue::Promise(handle_clone));
                            }
                            // Resolved or rejected — push the inner value
                            let inner = handle.get_value().unwrap_or(DriftValue::Undefined);
                            self.stack.push(inner);
                        }
                        _ => {
                            self.stack.push(val);
                        }
                    }
                }
                OpCode::ModuleInit => {
                    // No-op: sentinel for module entry
                }
            }
        }
    }

    // ── call dispatch ──

    fn handle_call(&mut self, arg_count: usize) -> Result<(), VmResult> {
        let callee_idx = self.stack.len() - arg_count - 1;
        let callee = self.stack.get(callee_idx).cloned().unwrap_or(DriftValue::Undefined);

        match callee {
            DriftValue::Function(func) => {
                if func.async_ {
                    // Collect args and delegate to tree-walker
                    let args: Vec<DriftValue> =
                        self.stack.drain(callee_idx + 1..).take(arg_count).collect();
                    let func_val = self.stack.pop().unwrap();
                    // Return the function and args for the tree-walker
                    if let DriftValue::Function(f) = func_val {
                        return Err(VmResult::DelegateToTreeWalker(Box::new(
                            DelegateToTreeWalkerData { func: f, args },
                        )));
                    }
                    Ok(())
                } else {
                    self.call_drift_function(func, callee_idx, arg_count)
                }
            }
            DriftValue::NativeFunction(native) => {
                let args: Vec<DriftValue> =
                    self.stack.drain(callee_idx + 1..).take(arg_count).collect();
                self.stack.truncate(callee_idx);
                // Run native function synchronously
                let result = futures::executor::block_on(native(args));
                self.stack.push(result);
                Ok(())
            }
            _ => {
                // Not callable — push Undefined and remove args
                self.stack.truncate(callee_idx);
                self.stack.push(DriftValue::Undefined);
                Ok(())
            }
        }
    }

    fn call_drift_function(
        &mut self,
        func: DriftFunction,
        callee_idx: usize,
        arg_count: usize,
    ) -> Result<(), VmResult> {
        // Check if the function has compiled bytecode
        let compiled_chunk = func.compiled_chunk.clone();

        if let Some(chunk) = compiled_chunk {
            // VM-compiled function call
            let args: Vec<DriftValue> =
                self.stack.drain(callee_idx + 1..).take(arg_count).collect();
            self.stack.truncate(callee_idx); // remove function reference

            let stack_start = self.stack.len();
            // Push args onto stack
            for arg in args {
                self.stack.push(arg);
            }

            // Push undefineds for remaining local slots
            let local_slots = chunk.local_count as usize;
            while self.stack.len() < stack_start + local_slots.max(arg_count) {
                self.stack.push(DriftValue::Undefined);
            }

            let initial_upvalues = Vec::new(); // Phase 5a: no upvalue capture between compiled functions
            self.frames.push(CallFrame::new(
                chunk,
                stack_start,
                initial_upvalues,
                Some(func.closure.clone()),
            ));
            Ok(())
        } else {
            // Tree-walker function — delegate
            let args: Vec<DriftValue> =
                self.stack.drain(callee_idx + 1..).take(arg_count).collect();
            self.stack.truncate(callee_idx);
            Err(VmResult::DelegateToTreeWalker(Box::new(DelegateToTreeWalkerData { func, args })))
        }
    }

    // ── return ──

    fn handle_return(&mut self) -> Result<Option<VmResult>, VmResult> {
        let result = self.stack.pop().unwrap_or(DriftValue::Undefined);

        self.close_upvalues_for_frame();

        let old_frame = self.frames.pop().unwrap();
        let stack_start = old_frame.stack_start;

        if self.frames.is_empty() {
            return Ok(Some(VmResult::Complete(result)));
        }

        // Restore caller's stack
        self.stack.truncate(stack_start);
        self.stack.push(result);
        Ok(None)
    }

    // ── exception handling ──

    fn handle_throw(&mut self, error_val: DriftValue) -> VmResult {
        // Unwind stack to nearest try handler
        while let Some(handler) = self.try_handlers.pop() {
            if handler.frame_depth <= self.frames.len() {
                // Unwind frames
                while self.frames.len() > handler.frame_depth {
                    self.close_upvalues_for_frame();
                    self.frames.pop();
                }
                // Restore stack
                self.stack.truncate(handler.stack_depth);
                self.stack.push(error_val);
                self.frames.last_mut().unwrap().ip = handler.handler_ip;
                return self.run_chunk_continuation();
            }
        }
        VmResult::Error(RuntimeError::User(error_val))
    }

    fn run_chunk_continuation(&mut self) -> VmResult {
        // Placeholder to re-enter the run loop
        // We need to continue the dispatch loop. Since we can't nest loops,
        // we return to the caller which should re-invoke run.
        // For Phase 5a, we use a simple approach: the throw handler
        // just positions us correctly and we continue.
        VmResult::Complete(DriftValue::Undefined)
    }

    // ── upvalue management ──

    fn close_upvalues_for_frame(&mut self) {
        if self.frames.last().is_some() {
            let stack_start = self.frames.last().unwrap().stack_start;
            let stack_end = self.stack.len();
            let to_close: Vec<usize> = self
                .open_upvalues
                .keys()
                .filter(|&&slot| slot >= stack_start && slot < stack_end)
                .copied()
                .collect();
            for slot in to_close {
                if let Some(uv) = self.open_upvalues.remove(&slot) {
                    let mut upvalue = uv.lock().unwrap();
                    if let Upvalue::Open(s) = &*upvalue {
                        let val = self.stack.get(*s).cloned().unwrap_or(DriftValue::Undefined);
                        *upvalue = Upvalue::Closed(val);
                    }
                }
            }
        }
    }

    // ── operator implementations ──

    fn handle_binary_op(&mut self, sub_op: u8) -> Result<(), RuntimeError> {
        let b = self.stack.pop().unwrap_or(DriftValue::Undefined);
        let a = self.stack.pop().unwrap_or(DriftValue::Undefined);

        let op = BinaryOpCode::from_byte(sub_op).unwrap_or(BinaryOpCode::Add);

        let result = match op {
            BinaryOpCode::Eq => DriftValue::Bool(a == b),
            BinaryOpCode::NotEq => DriftValue::Bool(a != b),
            BinaryOpCode::StrictEq => DriftValue::Bool(Self::strict_eq(&a, &b)),
            BinaryOpCode::StrictNotEq => DriftValue::Bool(!Self::strict_eq(&a, &b)),
            BinaryOpCode::Lt => Self::compare(&a, &b, |x, y| x < y)?,
            BinaryOpCode::Gt => Self::compare(&a, &b, |x, y| x > y)?,
            BinaryOpCode::Lte => Self::compare(&a, &b, |x, y| x <= y)?,
            BinaryOpCode::Gte => Self::compare(&a, &b, |x, y| x >= y)?,
            BinaryOpCode::Add => Self::add_values(a, b)?,
            BinaryOpCode::Sub => Self::num_op(a, b, |x, y| x - y)?,
            BinaryOpCode::Mul => Self::num_op(a, b, |x, y| x * y)?,
            BinaryOpCode::Div => Self::num_op(a, b, |x, y| x / y)?,
            BinaryOpCode::Rem => Self::num_op(a, b, |x, y| x % y)?,
            BinaryOpCode::Pow => Self::num_op(a, b, |x, y| x.powf(y))?,
            BinaryOpCode::And | BinaryOpCode::Or => {
                // Short-circuit handled at compile time; shouldn't reach here
                a
            }
        };

        self.stack.push(result);
        Ok(())
    }

    fn handle_unary_op(&mut self, sub_op: u8) -> Result<(), RuntimeError> {
        let val = self.stack.pop().unwrap_or(DriftValue::Undefined);

        let op = UnaryOpCode::from_byte(sub_op).unwrap_or(UnaryOpCode::Not);

        let result = match op {
            UnaryOpCode::Not => DriftValue::Bool(!val.is_truthy()),
            UnaryOpCode::Negate => match val {
                DriftValue::Number(n) => DriftValue::Number(-n),
                _ => return Err(RuntimeError::Type("cannot negate non-number value".to_string())),
            },
            UnaryOpCode::Plus => match val {
                DriftValue::Number(n) => DriftValue::Number(n),
                _ => {
                    return Err(RuntimeError::Type(
                        "cannot apply unary plus to non-number value".to_string(),
                    ));
                }
            },
            UnaryOpCode::Typeof => DriftValue::String(Arc::new(val.type_name().to_string())),
        };

        self.stack.push(result);
        Ok(())
    }

    // ── closure creation ──

    fn handle_new_closure(&mut self, inst: Instruction) -> Result<(), VmResult> {
        let const_idx = inst.operand() as usize;
        let frame = self.frames.last().unwrap();
        let meta = frame.chunk.constants.get(const_idx).cloned();

        match meta {
            Some(DriftValue::Object(meta_map)) => {
                let name = meta_map.get("name").map(|v| v.to_string_value()).unwrap_or_default();
                let async_ = meta_map.get("async").map(|v| v.is_truthy()).unwrap_or(false);
                let upvalue_count =
                    meta_map.get("upvalue_count").and_then(|v| v.to_number()).unwrap_or(0.0) as u16;
                let arg_count =
                    meta_map.get("arg_count").and_then(|v| v.to_number()).unwrap_or(0.0) as u16;
                let chunk_data = meta_map.get("__chunk_data").map(|v| v.to_string_value());

                // Capture current stack upvalues
                // Phase 5a: capture by stack slot for now
                let mut captured_upvalues = Vec::new();
                for _ in 0..upvalue_count {
                    let uv = Arc::new(Mutex::new(Upvalue::Closed(DriftValue::Undefined)));
                    captured_upvalues.push(uv);
                }

                // Reconstruct the function
                let func = DriftFunction {
                    name: if name.is_empty() { None } else { Some(name) },
                    async_,
                    params: Vec::new(), // params are encoded in the chunk
                    body: Vec::new(),   // body is the chunk
                    closure: self
                        .frames
                        .last()
                        .unwrap()
                        .closure_env
                        .clone()
                        .unwrap_or_else(|| Arc::new(Environment::new())),
                    compiled_chunk: None,
                    compiled_upvalues: Vec::new(),
                };

                self.stack.push(DriftValue::Function(func));
                let _ = (chunk_data, arg_count); // consumed later during full VM integration
                Ok(())
            }
            _ => {
                self.stack.push(DriftValue::Undefined);
                Ok(())
            }
        }
    }

    // ── helpers ──

    fn current_ip(&self) -> usize {
        self.frames.last().map(|f| f.ip).unwrap_or(0)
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

    fn compare<F>(a: &DriftValue, b: &DriftValue, f: F) -> Result<DriftValue, RuntimeError>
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

    fn add_values(a: DriftValue, b: DriftValue) -> Result<DriftValue, RuntimeError> {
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

    fn num_op<F>(a: DriftValue, b: DriftValue, f: F) -> Result<DriftValue, RuntimeError>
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compiler::Compiler;
    use crate::parser::ScriptParser;

    fn run_script(source: &str) -> VmResult {
        let stmts = ScriptParser::new().parse(source).expect("parse failed");
        let chunk = Compiler::new().compile_module(&stmts).expect("compile failed");
        let globals = Arc::new(Environment::new());
        let mut vm = Vm::new(globals);
        vm.run(Arc::new(chunk))
    }

    fn expect_number(result: VmResult, expected: f64) {
        match result {
            VmResult::Complete(DriftValue::Number(n)) => {
                assert!((n - expected).abs() < f64::EPSILON, "expected {}, got {}", expected, n);
            }
            other => panic!("expected Complete(Number({})), got {:?}", expected, other),
        }
    }

    fn expect_bool(result: VmResult, expected: bool) {
        match result {
            VmResult::Complete(DriftValue::Bool(b)) => {
                assert_eq!(b, expected);
            }
            other => panic!("expected Complete(Bool({})), got {:?}", expected, other),
        }
    }

    fn expect_string(result: VmResult, expected: &str) {
        match result {
            VmResult::Complete(DriftValue::String(s)) => {
                assert_eq!(*s, expected);
            }
            other => panic!("expected Complete(String({})), got {:?}", expected, other),
        }
    }

    #[test]
    fn test_vm_literal_number() {
        expect_number(run_script("42;"), 42.0);
    }

    #[test]
    fn test_vm_string_literal() {
        expect_string(run_script(r#""hello";"#), "hello");
    }

    #[test]
    fn test_vm_bool_literal() {
        expect_bool(run_script("true;"), true);
        expect_bool(run_script("false;"), false);
    }

    #[test]
    fn test_vm_null_undefined() {
        match run_script("null;") {
            VmResult::Complete(DriftValue::Null) => {}
            other => panic!("expected Null, got {:?}", other),
        }
        match run_script("undefined;") {
            VmResult::Complete(DriftValue::Undefined) => {}
            other => panic!("expected Undefined, got {:?}", other),
        }
    }

    #[test]
    fn test_vm_arithmetic() {
        expect_number(run_script("1 + 2;"), 3.0);
        expect_number(run_script("5 - 3;"), 2.0);
        expect_number(run_script("4 * 3;"), 12.0);
        expect_number(run_script("10 / 2;"), 5.0);
        expect_number(run_script("7 % 3;"), 1.0);
        expect_number(run_script("2 ** 3;"), 8.0);
    }

    #[test]
    fn test_vm_string_concat() {
        expect_string(run_script("'hello' + ' ' + 'world';"), "hello world");
    }

    #[test]
    fn test_vm_comparison() {
        expect_bool(run_script("5 > 3;"), true);
        expect_bool(run_script("5 < 3;"), false);
        expect_bool(run_script("5 >= 5;"), true);
        expect_bool(run_script("3 <= 5;"), true);
    }

    #[test]
    fn test_vm_equality() {
        expect_bool(run_script("null == null;"), true);
        expect_bool(run_script("null == undefined;"), true);
        expect_bool(run_script("5 === 5;"), true);
        expect_bool(run_script("5 !== 3;"), true);
        expect_bool(run_script("'a' === 'a';"), true);
        expect_bool(run_script("5 === '5';"), false);
    }

    #[test]
    fn test_vm_logical_and() {
        expect_bool(run_script("true && true;"), true);
        expect_bool(run_script("true && false;"), false);
        expect_number(run_script("1 && 2;"), 2.0);
    }

    #[test]
    fn test_vm_logical_or() {
        expect_bool(run_script("false || true;"), true);
        expect_bool(run_script("false || false;"), false);
        expect_number(run_script("1 || 2;"), 1.0);
    }

    #[test]
    fn test_vm_unary() {
        expect_bool(run_script("!true;"), false);
        expect_bool(run_script("!false;"), true);
        expect_bool(run_script("!!'hello';"), true);
        expect_bool(run_script("!!0;"), false);
        expect_number(run_script("-5;"), -5.0);
    }

    #[test]
    fn test_vm_variable_decl() {
        expect_number(run_script("const x = 42; x;"), 42.0);
    }

    #[test]
    fn test_vm_conditional() {
        expect_number(run_script("true ? 1 : 2;"), 1.0);
        expect_number(run_script("false ? 1 : 2;"), 2.0);
    }

    #[test]
    fn test_vm_array() {
        match run_script("[1, 2, 3];") {
            VmResult::Complete(DriftValue::Array(arr)) => {
                assert_eq!(arr.len(), 3);
            }
            other => panic!("expected Array, got {:?}", other),
        }
    }

    #[test]
    fn test_vm_object() {
        match run_script("({ a: 1, b: 2 });") {
            VmResult::Complete(DriftValue::Object(map)) => {
                assert_eq!(map.len(), 2);
            }
            other => panic!("expected Object, got {:?}", other),
        }
    }

    #[test]
    fn test_vm_if_statement() {
        expect_number(run_script("if (true) { 1; } else { 2; }"), 1.0);
        expect_number(run_script("if (false) { 1; } else { 2; }"), 2.0);
    }

    #[test]
    fn test_vm_while_loop() {
        expect_number(run_script("let i = 0; while (i < 3) { i = i + 1; } i;"), 3.0);
    }

    #[test]
    fn test_vm_function_call_simple() {
        // Simple non-capturing function should compile and run
        let source = "function add(a, b) { return a + b; } add(2, 3);";
        let stmts = ScriptParser::new().parse(source).expect("parse failed");
        let chunk = Compiler::new().compile_module(&stmts).expect("compile failed");
        let globals = Arc::new(Environment::new());
        let mut vm = Vm::new(globals);
        let result = vm.run(Arc::new(chunk));
        // Function calls may delegate to tree-walker for now
        match result {
            VmResult::Complete(DriftValue::Number(n)) => {
                assert!((n - 5.0).abs() < f64::EPSILON);
            }
            VmResult::DelegateToTreeWalker(_) => {
                // Expected in Phase 5a for function calls without compiled bytecode
            }
            other => panic!("unexpected result: {:?}", other),
        }
    }

    #[test]
    fn test_vm_template_literal() {
        expect_string(run_script("const name = 'world'; `Hello ${name}!`;"), "Hello world!");
    }

    #[test]
    fn test_vm_nested_blocks() {
        expect_number(run_script("const x = 1; { const x = 2; } x;"), 1.0);
    }

    #[test]
    fn test_vm_array_index_read() {
        expect_number(run_script("const a = [10, 20, 30]; a[1];"), 20.0);
    }

    #[test]
    fn test_vm_array_negative_index_read_is_undefined() {
        // A negative index must not alias element 0 via a saturating cast.
        match run_script("const a = [10, 20, 30]; a[-1];") {
            VmResult::Complete(DriftValue::Undefined) => {}
            other => panic!("expected Undefined, got {:?}", other),
        }
    }

    #[test]
    fn test_vm_array_fractional_index_read_is_undefined() {
        match run_script("const a = [10, 20, 30]; a[1.5];") {
            VmResult::Complete(DriftValue::Undefined) => {}
            other => panic!("expected Undefined, got {:?}", other),
        }
    }

    #[test]
    fn test_vm_set_index_huge_index_rejected() {
        // A single out-of-range assignment must surface as a catchable Range
        // error rather than driving a multi-GB allocation.
        match run_script("const a = [1, 2, 3]; a[1000000000] = 1; a;") {
            VmResult::Error(RuntimeError::Range(msg)) => {
                assert!(msg.contains("array index"), "got {}", msg)
            }
            other => panic!("expected Range error, got {:?}", other),
        }
    }

    #[test]
    fn test_vm_set_index_negative_rejected() {
        match run_script("const a = [1, 2, 3]; a[-1] = 9; a;") {
            VmResult::Error(RuntimeError::Range(_)) => {}
            other => panic!("expected Range error, got {:?}", other),
        }
    }
}
